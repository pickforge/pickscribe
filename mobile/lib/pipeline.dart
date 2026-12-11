import 'dart:async';
import 'dart:io';
import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import 'dictionary.dart';
import 'history.dart';
import 'live.dart';
import 'models.dart';
import 'pauses.dart';
import 'settings.dart';
import 'whisper.dart';

const pipelineChannel = MethodChannel('pickscribe/pipeline');
const sampleRate = 16000;

typedef ModelLoader = Future<Transcriber> Function(String path);
typedef LiveLoader = Future<LiveTranscriber> Function(String dir);

/// Turns a recording from the bubble into text and keeps it in History. The audio arrives
/// while the user speaks. A streaming model decodes it as it comes and sends the text so far
/// to the bubble. With Whisper, each part that ends at a pause is transcribed right away, so
/// only the last part is left when the user stops. It runs on the app's single engine, so
/// the model stays loaded between dictations.
class Pipeline {
  Pipeline({
    required this.models,
    required this.settings,
    required this.dictionary,
    required this.history,
    ModelLoader? loadModel,
    LiveLoader? loadLive,
    int Function()? countBigCores,
    this.restAfter = const Duration(minutes: 5),
  }) : _loadModel = loadModel ?? Whisper.load,
       _loadLive = loadLive ?? LiveEngine.load,
       _countBigCores = countBigCores ?? bigCores;

  /// How long the models stay loaded after the last dictation or bubble. A loaded Whisper
  /// model holds about 1 GB, and on the NPU it keeps a session open there. Loading again
  /// takes a few seconds, while the user speaks.
  final Duration restAfter;

  final ModelManager models;
  final SettingsStore settings;
  final DictionaryStore dictionary;
  final HistoryStore history;
  final ModelLoader _loadModel;
  final LiveLoader _loadLive;
  final int Function() _countBigCores;

  Transcriber? _model;
  String? _loadedPath;
  _Recording? _recording;
  Future<void> _queue = Future.value();
  int _jobs = 0;
  int _cancelledThrough = 0;

  // The job that Whisper runs now, or ran last.
  int _running = 0;
  int _cancels = 0;

  // A result that the bubble has not taken yet. History gets it when the bubble has.
  HistoryItem? _staged;

  Future<LiveTranscriber>? _live;
  String? _livePath;
  Future<void> _liveGone = Future.value();
  _LiveDictation? _dictation;

  // Above zero while a screen runs its own copies of the models, one screen at a time.
  int _suspended = 0;
  Future<void> _suspensions = Future.value();
  bool _warmWaits = false;
  Timer? _rest;
  Completer<void>? _idle;
  int _begins = 0;

  void listen() => pipelineChannel.setMethodCallHandler((call) async {
    final args = call.arguments as Map?;
    switch (call.method) {
      case 'warm':
        warm();
        return null;
      case 'rest':
        restNow();
        return null;
      case 'begin':
        begin(args!['session'] as int, thermal: args['thermal'] as int? ?? 0);
        return null;
      case 'audio':
        audio(
          args!['session'] as int,
          args['pcm'] as Float32List,
          thermal: args['thermal'] as int?,
        );
        return null;
      case 'finish':
        return finish(
          args!['session'] as int,
          args['pcm'] as Float32List,
          app: args['app'] as String?,
          thermal: args['thermal'] as int?,
        );
      case 'cancel':
        cancel();
        return null;
      case 'delivered':
        return delivered(args!['id'] as String, args['ok'] as bool);
      default:
        throw MissingPluginException(call.method);
    }
  });

  /// Loads the streaming model when the bubble shows, before the first tap. Without this, the
  /// first dictation after the app starts waits several seconds for the model. Also frees a
  /// loaded model that is no longer the selected one, or whose files were deleted.
  void warm() {
    if (_recording != null || _dictation != null) return;
    if (_suspended > 0) {
      _warmWaits = true;
      return;
    }
    _tidy();
    final model = _currentModel();
    if (model is StreamingModel) {
      _liveAt(models.dirOf(model).path).ignore();
      _scheduleRest();
    }
  }

  /// Runs [work] with no model loaded, for a screen that loads its own copies: two copies of
  /// a model may not fit in memory. One [work] runs at a time. Until it ends, the bubble's
  /// warm-up loads nothing. A dictation is never refused: it loads its model, and frees it
  /// again when it ends, so [work] calls [settled] before each model it loads.
  Future<T> suspend<T>(Future<T> Function() work) {
    final result = _suspensions.then((_) async {
      _suspended++;
      try {
        await settled();
        return await work();
      } finally {
        _suspended--;
        if (_warmWaits) {
          _warmWaits = false;
          warm();
        }
      }
    });
    _suspensions = result.then((_) {}, onError: (Object _) {});
    return result;
  }

  /// Completes when no dictation is in progress and the models that [_tidy] frees have left
  /// memory: every model during [suspend].
  Future<void> settled() async {
    while (true) {
      while (_busy) {
        await (_idle ??= Completer()).future;
      }
      _tidy();
      final begins = _begins;
      await Future.wait([_liveGone, _queue]);
      // A dictation that began meanwhile, even one that has ended, left new work to wait for.
      if (begins == _begins) return;
    }
  }

  bool get _busy => _recording != null || _dictation != null;

  /// Immediately frees any loaded models when no dictation is running, such as when the
  /// screen turns off or Android reports memory pressure.
  void restNow() {
    if (_busy) return;
    _rest?.cancel();
    _rest = null;
    _freeLive();
    _freeWhisper();
  }

  // Frees every loaded model that the next dictation will not use: all of them while a
  // screen runs its own copies.
  void _tidy() {
    if (_busy) return;
    _idle?.complete();
    _idle = null;
    final model = _suspended > 0 ? null : _currentModel();
    if (model is! StreamingModel || models.dirOf(model).path != _livePath) _freeLive();
    _freeWhisper(keep: model is WhisperModel ? models.fileOf(model).path : null);
    if (_model == null && _live == null) {
      _rest?.cancel();
      _rest = null;
      return;
    }
    _scheduleRest();
  }

  void _scheduleRest() {
    // The rest counts from the end of the last dictation or warm-up, so showing the bubble
    // again does not keep postponing unload forever.
    _rest ??= Timer(restAfter, () {
      _rest = null;
      if (_busy) return;
      _freeLive();
      _freeWhisper();
    });
  }

  /// Starts recording [session] and loads the model while the user speaks. [thermal] is
  /// Android's thermal status, which lowers the Whisper thread count on a hot phone. Throws
  /// when no model is downloaded, so the bubble stops before the user speaks.
  void begin(int session, {int thermal = 0}) {
    final model = _currentModel();
    if (model == null) {
      throw PlatformException(code: 'model', message: 'Open PickScribe and download a model.');
    }
    _rest?.cancel();
    _rest = null;
    _staged = null;
    _begins++;
    if (model is StreamingModel) {
      _recording = null;
      _beginLive(session, models.dirOf(model).path);
      return;
    }
    _dictation = null;
    final liveGone = _freeLive();
    // The recording keeps the model it began with, so a switch on the Models screen while
    // the user speaks does not cost the dictation.
    final path = models.fileOf(model as WhisperModel).path;
    _recording = _Recording(session, path, bigCores: _countBigCores(), thermal: thermal);
    // Not through _enqueue, so a cancel cannot let Whisper load beside the streaming model.
    _queue = _queue.then((_) => liveGone);
    _enqueue((job) => _load(path)).ignore();
  }

  /// Adds audio to [session]. With Whisper, transcribes the part before a pause, if one ended.
  /// [thermal] is Android's thermal status now, when it is known.
  void audio(int session, Float32List pcm, {int? thermal}) {
    final dictation = _dictation;
    if (dictation != null) {
      if (dictation.session == session && !dictation.finishing) dictation.add(pcm);
      return;
    }
    final recording = _recording;
    if (recording == null || recording.session != session) return;
    recording.thermal = thermal ?? recording.thermal;
    recording.add(pcm);
    final cut = recording.levels.cut(recording.partStart);
    if (cut != null) {
      _addPart(recording, cut);
    } else {
      _followTail(recording);
    }
  }

  /// Adds the last audio of [session], waits for every part, and applies the dictionary.
  /// Returns the text and the id to pass to [delivered], which adds it to History.
  Future<Map<String, Object>> finish(
    int session,
    Float32List pcm, {
    String? app,
    int? thermal,
  }) async {
    try {
      return await _finish(session, pcm, app, thermal);
    } finally {
      // A model that was deleted or replaced while the user spoke is freed now.
      _tidy();
    }
  }

  Future<Map<String, Object>> _finish(
    int session,
    Float32List pcm,
    String? app,
    int? thermal,
  ) async {
    // A cancel from here on drops the result, even when the transcription still ends well.
    final cancels = _cancels;
    final dictation = _dictation;
    if (dictation != null && dictation.session == session) {
      return _finishLive(dictation, pcm, cancels, app: app);
    }
    final recording = _recording;
    if (recording == null || recording.session != session) throw _cancelled();
    _recording = null;
    recording.thermal = thermal ?? recording.thermal;
    recording.add(pcm, last: true);
    if (recording.parts.isEmpty && recording.peakWindowRms() < _minSpeechRms) {
      _dropTail(recording);
      return {'text': ''};
    }
    final clock = Stopwatch()..start();
    // Parts may wait behind a slow one, so the audio left is still cut into parts.
    for (
      var cut = recording.levels.cut(recording.partStart);
      cut != null;
      cut = recording.levels.cut(recording.partStart)
    ) {
      _addPart(recording, cut);
    }
    _addPart(recording, recording.length, last: true);
    final parts = await Future.wait(recording.parts);
    final transcript = parts.where((part) => part.isNotEmpty).join(' ');
    final audioMs = recording.length * 1000 ~/ sampleRate;
    // Timings only: logs never hold dictated text.
    debugPrint(
      'PickScribe: ${settings.settings.model}, ${audioMs}ms audio in ${parts.length} parts, '
      'first text ${recording.firstTextMs ?? '-'}ms after begin, '
      '${recording.tailsUsed} of ${recording.tails} tails used, '
      '${clock.elapsedMilliseconds}ms after stop',
    );
    return _keep(transcript, audioMs, app, cancels);
  }

  /// Applies the dictionary to [transcript] and holds the result for the bubble, unless a
  /// cancel came after the stop tap, when [cancels] was read. History gets the text in
  /// [delivered], so a dictation that is cancelled before the bubble takes it is never stored.
  Future<Map<String, Object>> _keep(
    String transcript,
    int audioMs,
    String? app,
    int cancels,
  ) async {
    if (cancels != _cancels) throw _cancelled();
    final text = dictionary.dictionary.apply(transcript);
    if (text.trim().isEmpty) return {'text': ''};
    final now = DateTime.now();
    final item = HistoryItem(
      id: now.microsecondsSinceEpoch.toString(),
      at: now,
      text: text,
      transcript: transcript,
      audioMs: audioMs,
      app: app,
    );
    _staged = item;
    return {'id': item.id, 'text': text};
  }

  /// Adds the result [id] to History, now that the bubble took it. [ok] is false when the
  /// text could not be inserted. Returns false when History could not keep it.
  Future<bool> delivered(String id, bool ok) async {
    final item = _staged;
    if (item == null || item.id != id) return false;
    _staged = null;
    try {
      await history.add(item.copyWith(delivered: ok));
    } on FileSystemException {
      // A full disk must not cost the dictation: the text went to the field or the
      // clipboard. The bubble must not say that History kept it.
      return false;
    }
    return true;
  }

  /// Drops the recording, every transcription that started before now, and a result that
  /// the bubble has not taken yet.
  void cancel() {
    final dictation = _dictation;
    _dictation = null;
    dictation?.engine?.cancel(dictation.session);
    _recording = null;
    _cancelledThrough = _jobs;
    _cancels++;
    _model?.abort();
    _staged = null;
    _tidy();
  }

  /// Queues the part of [recording] from its last cut to [end]. A tail transcribed in the
  /// same pause serves as the part. Silent parts and clicks are skipped, except a last part
  /// that would leave the recording with none.
  void _addPart(_Recording recording, int end, {bool last = false}) {
    final start = recording.partStart;
    recording.partStart = end;
    final tail = recording.tail;
    // A cut inside the tail, such as the forced cut of a long part, cannot use it.
    if (tail != null &&
        tail.start == start &&
        tail.end <= end &&
        recording.wordless(tail.end, end)) {
      recording.tail = null;
      recording.tailsUsed++;
      _queuePart(recording, (job) => _reuse(job, recording, tail, start, end));
      return;
    }
    _dropTail(recording);
    final levels = recording.levels;
    final (from, to) = levels.speech(start, end) ?? (start, start);
    final spoken = levels.spoken(from, to);
    if (spoken < _minSpoken) {
      if (!last || recording.parts.isNotEmpty || end <= start) return;
      if (spoken > 0) {
        _queuePart(recording, (job) => _hear(job, recording, from, to));
      } else if (!levels.hasFloor) {
        _queuePart(recording, (job) => _hear(job, recording, start, end));
      }
      return;
    }
    _queuePart(recording, (job) => _hear(job, recording, from, to));
  }

  void _queuePart(_Recording recording, Future<String> Function(int job) work) {
    final part = _enqueue((job) async {
      final text = await work(job);
      _accept(recording, text);
      return text;
    });
    // finish reports a failed part; until then, nothing else should.
    part.ignore();
    recording.parts.add(part);
  }

  /// The text of [tail] for the part from [start] to [end]. A tail that failed, for any
  /// reason but a cancel, is heard again.
  Future<String> _reuse(int job, _Recording recording, _Tail tail, int start, int end) async {
    try {
      return await tail.text;
    } on Object {
      if (job <= _cancelledThrough) rethrow;
      final (from, to) = recording.levels.speech(start, end) ?? (start, end);
      return _hear(job, recording, from, to);
    }
  }

  /// Starts transcribing the audio after the last part while the user is quiet, in case the
  /// stop tap comes next. Drops a tail that speech has followed, and stops it if it runs, so
  /// the next part does not wait for it.
  void _followTail(_Recording recording) {
    final tail = recording.tail;
    if (tail != null && !recording.wordless(tail.end, recording.length)) _dropTail(recording);
    final start = recording.partStart;
    final since = recording.tail?.end ?? start;
    if (!recording.levels.settled(since)) return;
    _dropTail(recording);
    final end = recording.length;
    final levels = recording.levels;
    final (from, to) = levels.speech(start, end) ?? (start, start);
    if (levels.spoken(from, to) < _minSpoken) return;
    final next = recording.tail = _Tail(start, end);
    recording.tails++;
    next.text = _enqueue((job) async {
      // A tail that speech followed before its turn is never transcribed.
      if (next.dropped) return '';
      next.job = job;
      final text = await _hear(job, recording, from, to, dropped: () => next.dropped);
      if (!next.dropped && recording.tail == next && text.isNotEmpty) {
        _caption(recording.session, recording.heard.isEmpty ? text : '${recording.heard} $text');
      }
      return text;
    });
    next.text.ignore();
  }

  void _dropTail(_Recording recording) {
    final tail = recording.tail;
    if (tail == null) return;
    recording.tail = null;
    tail.dropped = true;
    // Whisper takes one job at a time, so only the job that runs now can be stopped.
    if (tail.job != null && tail.job == _running) _model?.abort();
  }

  /// Adds [text], the next part of [recording], to the text so far.
  void _accept(_Recording recording, String text) {
    if (text.isEmpty) return;
    // The end of the text so far, so the next part continues the sentence.
    recording.context = text.substring(max(0, text.length - 200));
    // Parts end in order, so the caption grows by one part at each pause.
    recording.heard = recording.heard.isEmpty ? text : '${recording.heard} $text';
    recording.firstTextMs ??= recording.clock.elapsedMilliseconds;
    _caption(recording.session, recording.heard);
  }

  /// Transcribes samples [from] to [to]. A job that is [dropped] before Whisper starts it
  /// ends at once.
  Future<String> _hear(
    int job,
    _Recording recording,
    int from,
    int to, {
    bool Function()? dropped,
  }) => _transcribe(job, recording, recording.copy(from, to), dropped: dropped);

  Future<String> _transcribe(
    int job,
    _Recording recording,
    Float32List pcm, {
    bool Function()? dropped,
  }) async {
    final config = settings.settings;
    final whisper = await _load(recording.path);
    if (job <= _cancelledThrough) throw _cancelled();
    _running = job;
    whisper.clearAbort();
    // From here on, a drop stops Whisper through abort.
    if (dropped?.call() ?? false) throw _cancelled();
    final Transcription transcription;
    try {
      transcription = await whisper.transcribe(
        pcm,
        // Each part picks its own language, so a dictation can switch languages at a pause.
        languages: config.languages,
        prompt: [
          dictionary.dictionary.prompt,
          recording.context,
        ].where((text) => text.isNotEmpty).join(' '),
        // The heat is read now, since the phone can throttle while the user speaks.
        threads: whisperThreads(
          config.threads,
          bigCores: recording.bigCores,
          thermal: recording.thermal,
        ),
        beamSize: config.beamSize,
      );
    } on WhisperCancelled {
      throw _cancelled();
    } on WhisperException catch (error) {
      throw PlatformException(code: 'whisper', message: error.message);
    }
    // A decode that was past its last abort check ends well after a cancel.
    if (job <= _cancelledThrough) throw _cancelled();
    return dropRepeats(transcription.text);
  }

  /// Runs [work] after every earlier job, unless a cancel comes first.
  Future<T> _enqueue<T>(Future<T> Function(int job) work) {
    final job = ++_jobs;
    final result = _queue.then((_) {
      if (job <= _cancelledThrough) throw _cancelled();
      return work(job);
    });
    _queue = result.then((_) {}, onError: (_) {});
    return result;
  }

  SpeechModel? _currentModel() {
    final model = modelById(settings.settings.model);
    return model != null && models.isDownloaded(model) ? model : null;
  }

  /// Frees Whisper, unless the loaded model is [keep]. Completes when it has gone.
  Future<void> _freeWhisper({String? keep}) {
    // Not through _enqueue, so a cancel cannot skip it.
    return _queue = _queue.then((_) async {
      if (_loadedPath == keep) return;
      final model = _model;
      _model = null;
      _loadedPath = null;
      await model?.dispose();
      if (_model == null && _live == null) {
        _rest?.cancel();
        _rest = null;
      }
    });
  }

  void _beginLive(int session, String dir) {
    final dictation = _dictation = _LiveDictation(session);
    final live = dictation.live = _liveAt(dir);
    dictation.ready = live.then((engine) {
      if (_dictation == dictation) {
        dictation.attach(engine, liveLanguage(settings.settings.languages));
      }
      return engine;
    });
    // finish reports a failed load; until then, nothing else should.
    dictation.ready.ignore();
  }

  /// The streaming engine for the model in [dir], loading it on first use. Whisper and the
  /// streaming model together would hold about 2 GB, so the load starts when Whisper and an
  /// earlier engine have left memory.
  Future<LiveTranscriber> _liveAt(String dir) {
    final whisperGone = _freeWhisper();
    final live = _live;
    if (live != null && _livePath == dir) return live;
    final liveGone = _freeLive();
    late final Future<LiveTranscriber> loading;
    loading = _live = Future.wait([whisperGone, liveGone])
        .then((_) {
          // A load that was freed while it waited does not start.
          if (!identical(_live, loading)) throw const LiveCancelled();
          return _loadLive(dir);
        })
        .then((engine) {
          engine.partials.listen(_showPartial);
          return engine;
        });
    _livePath = dir;
    // A failed load is tried again at the next dictation.
    loading
        .then(
          (_) {},
          onError: (Object _) {
            if (_live != loading) return;
            _live = null;
            _livePath = null;
          },
        )
        .ignore();
    return loading;
  }

  /// Frees the streaming model. Completes when every engine that was loaded has gone.
  Future<void> _freeLive() {
    final live = _live;
    _live = null;
    _livePath = null;
    if (live == null) return _liveGone;
    final earlier = _liveGone;
    return _liveGone = live
        .then((engine) => engine.dispose(), onError: (Object _) {})
        .then((_) => earlier);
  }

  void _showPartial(LivePartial partial) {
    final dictation = _dictation;
    if (dictation == null || dictation.session != partial.session) return;
    dictation.firstPartialMs ??= dictation.clock.elapsedMilliseconds;
    _caption(partial.session, partial.text);
  }

  /// Shows the end of [heard] beside the bubble of [session].
  void _caption(int session, String heard) {
    // Slice before applying dictionary rules so long transcripts stay O(1), keeping extra
    // leading slack on a word boundary so replacements near the 200-char window stay intact.
    final tail = _captionSlice(heard);
    final text = dictionary.dictionary.apply(tail);
    pipelineChannel.invokeMethod('partial', {
      'session': session,
      'text': text.substring(max(0, text.length - 200)),
    }).ignore();
  }

  static String _captionSlice(String heard) {
    const window = 260;
    if (heard.length <= window) return heard;
    var start = heard.length - window;
    final space = heard.indexOf(' ', start);
    if (space >= 0 && heard.length - space - 1 >= 200) start = space + 1;
    return heard.substring(start);
  }

  Future<Map<String, Object>> _finishLive(
    _LiveDictation dictation,
    Float32List pcm,
    int cancels, {
    String? app,
  }) async {
    dictation.add(pcm);
    dictation.finishing = true;
    final stop = Stopwatch()..start();
    final String transcript;
    try {
      final engine = await dictation.ready;
      if (_dictation != dictation) throw _cancelled();
      transcript = await engine.finish(dictation.session);
    } on LiveCancelled {
      if (_dictation == dictation) _dictation = null;
      throw _cancelled();
    } on PlatformException {
      rethrow;
    } catch (error) {
      if (_dictation == dictation) _dictation = null;
      // The next dictation loads the model again. An engine that a later dictation loaded
      // is not this one's to free.
      if (identical(_live, dictation.live)) _freeLive();
      throw PlatformException(code: 'engine', message: '$error');
    }
    if (_dictation != dictation) throw _cancelled();
    _dictation = null;
    final audioMs = dictation.samples * 1000 ~/ sampleRate;
    // Timings only: logs never hold dictated text.
    debugPrint(
      'PickScribe: ${settings.settings.model}, ${audioMs}ms audio, '
      'first text ${dictation.firstPartialMs ?? '-'}ms after begin, '
      '${stop.elapsedMilliseconds}ms after stop',
    );
    return _keep(transcript, audioMs, app, cancels);
  }

  Future<Transcriber> _load(String path) async {
    if (_loadedPath != path) {
      final old = _model;
      _model = null;
      _loadedPath = null;
      await old?.dispose();
      _model = await _loadModel(path);
      _loadedPath = path;
      // A dictation cancelled while the first load was in flight ran `_tidy()` while `_model`
      // was still null; arm the idle unload timer now if we are idle.
      if (!_busy) _scheduleRest();
    }
    return _model!;
  }

  static PlatformException _cancelled() =>
      PlatformException(code: 'cancelled', message: 'Cancelled');
}

/// One dictation with a streaming model. Audio waits here until the model has loaded.
class _LiveDictation {
  _LiveDictation(this.session);

  final int session;
  final clock = Stopwatch()..start();

  /// The load this dictation uses, and [ready], which ends once the stream has started.
  late final Future<LiveTranscriber> live;
  late final Future<LiveTranscriber> ready;
  LiveTranscriber? engine;
  final _waiting = <Float32List>[];
  int samples = 0;
  int? firstPartialMs;

  /// True after the stop tap, when only the last audio may still arrive.
  bool finishing = false;

  void add(Float32List pcm) {
    samples += pcm.length;
    final engine = this.engine;
    if (engine == null) {
      _waiting.add(pcm);
    } else {
      engine.audio(session, pcm);
    }
  }

  void attach(LiveTranscriber engine, String language) {
    engine.start(session, language);
    for (final pcm in _waiting) {
      engine.audio(session, pcm);
    }
    _waiting.clear();
    this.engine = engine;
  }
}

/// One recording from the bubble, with the parts already sent for transcription.
class _Recording {
  _Recording(this.session, this.path, {required this.bigCores, required this.thermal});

  final int session;

  /// The Whisper model file.
  final String path;
  final int bigCores;

  /// Android's thermal status, as of the last audio.
  int thermal;
  final levels = SpeechLevels();
  final parts = <Future<String>>[];
  Float32List _audio = Float32List(30 * sampleRate);
  int length = 0;

  /// Where the next part starts.
  int partStart = 0;

  String context = '';

  /// The text of the parts transcribed so far, for the caption.
  String heard = '';
  final clock = Stopwatch()..start();
  int? firstTextMs;

  /// The audio after the last part, transcribed ahead of time.
  _Tail? tail;
  int tails = 0;
  int tailsUsed = 0;

  /// Whether samples [start] to [end] hold no word: quiet, or a click such as the stop tap.
  bool wordless(int start, int end) => levels.spoken(start, end) < _minSpoken;

  /// Adds [pcm]. The [last] audio of a recording is measured to its end.
  void add(Float32List pcm, {bool last = false}) {
    if (length + pcm.length > _audio.length) {
      final grown = Float32List(max(_audio.length * 2, length + pcm.length));
      grown.setRange(0, length, _audio);
      _audio = grown;
    }
    _audio.setRange(length, length + pcm.length, pcm);
    length += pcm.length;
    if (last) {
      levels.addRest(_audio, length);
    } else {
      levels.add(_audio, length);
    }
  }

  Float32List copy(int start, int end) => Float32List.sublistView(_audio, start, end).sublist(0);

  /// Loudest 100 ms window RMS, matching desktop `peak_window_rms`, to skip silent recordings.
  double peakWindowRms() {
    const window = sampleRate ~/ 10;
    var peak = 0.0;
    for (var start = 0; start < length; start += window) {
      final end = min(start + window, length);
      var sum = 0.0;
      for (var i = start; i < end; i++) {
        final s = _audio[i];
        sum += s * s;
      }
      final value = sqrt(sum / (end - start));
      if (value > peak) peak = value;
    }
    return peak;
  }
}

/// Audio from [start] to [end], transcribed while the user is quiet. It is right only while
/// no speech follows [end].
class _Tail {
  _Tail(this.start, this.end);

  final int start;
  final int end;
  late Future<String> text;

  /// The queue job that transcribes it, once it runs.
  int? job;

  /// Whether speech followed it, so its text is never used.
  bool dropped = false;
}

// 120 ms of speech: less is a click or a breath.
const _minSpoken = 4 * SpeechLevels.frame;

// Recordings quieter than this hold no speech; Whisper would invent text for them.
const _minSpeechRms = 0.008;
