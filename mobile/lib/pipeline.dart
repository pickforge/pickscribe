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
  }) : _loadModel = loadModel ?? Whisper.load,
       _loadLive = loadLive ?? LiveEngine.load,
       _countBigCores = countBigCores ?? bigCores;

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

  Future<LiveTranscriber>? _live;
  String? _livePath;
  _LiveDictation? _dictation;

  void listen() => pipelineChannel.setMethodCallHandler((call) async {
    final args = call.arguments as Map?;
    switch (call.method) {
      case 'warm':
        warm();
        return null;
      case 'begin':
        begin(args!['session'] as int, thermal: args['thermal'] as int? ?? 0);
        return null;
      case 'audio':
        audio(args!['session'] as int, args['pcm'] as Float32List);
        return null;
      case 'finish':
        return finish(
          args!['session'] as int,
          args['pcm'] as Float32List,
          app: args['app'] as String?,
        );
      case 'cancel':
        cancel();
        return null;
      case 'delivered':
        await history.markDelivered(args!['id'] as String, args['ok'] as bool);
        return null;
      default:
        throw MissingPluginException(call.method);
    }
  });

  /// Loads the streaming model when the bubble shows, before the first tap. Without this, the
  /// first dictation after the app starts waits several seconds for the model.
  void warm() {
    if (_recording != null || _dictation != null) return;
    final model = _currentModel();
    if (model is! StreamingModel) {
      // The streaming model must not stay loaded after a switch to Whisper.
      _freeLive();
      return;
    }
    _freeWhisper();
    _liveAt(models.dirOf(model).path).ignore();
  }

  /// Frees the streaming model for a screen that loads its own copy, and completes when a
  /// load in progress has ended. The next dictation or bubble loads the model again.
  Future<void> release() async {
    if (_dictation != null) return;
    final live = _live;
    _freeLive();
    await live?.then((_) {}, onError: (Object _) {});
  }

  /// Starts recording [session] and loads the model while the user speaks. [thermal] is
  /// Android's thermal status, which lowers the Whisper thread count on a hot phone.
  void begin(int session, {int thermal = 0}) {
    final model = _currentModel();
    if (model is StreamingModel) {
      _recording = null;
      _beginLive(session, models.dirOf(model).path);
      return;
    }
    _dictation = null;
    _freeLive();
    final threads = whisperThreads(
      settings.settings.threads,
      bigCores: _countBigCores(),
      thermal: thermal,
    );
    _recording = _Recording(session, threads);
    _enqueue((job) async {
      if (model is WhisperModel) await _load(models.fileOf(model).path);
    }).ignore();
  }

  /// Adds audio to [session]. With Whisper, transcribes the part before a pause, if one ended.
  void audio(int session, Float32List pcm) {
    final dictation = _dictation;
    if (dictation != null) {
      if (dictation.session == session && !dictation.finishing) dictation.add(pcm);
      return;
    }
    final recording = _recording;
    if (recording == null || recording.session != session) return;
    recording.add(pcm);
    final cut = recording.levels.cut(recording.partStart);
    if (cut != null) _addPart(recording, cut);
  }

  /// Adds the last audio of [session], waits for every part, applies the dictionary, and adds
  /// the text to History. Returns the History id and the text.
  Future<Map<String, Object>> finish(int session, Float32List pcm, {String? app}) async {
    final dictation = _dictation;
    if (dictation != null && dictation.session == session) {
      return _finishLive(dictation, pcm, app: app);
    }
    final recording = _recording;
    if (recording == null || recording.session != session) throw _cancelled();
    _recording = null;
    recording.add(pcm);
    final clock = Stopwatch()..start();
    _addPart(recording, recording.length, last: true);
    final parts = await Future.wait(recording.parts);
    final transcript = parts.where((part) => part.isNotEmpty).join(' ');
    final audioMs = recording.length * 1000 ~/ sampleRate;
    // Timings only: logs never hold dictated text.
    debugPrint(
      'PickScribe: ${settings.settings.model}, ${audioMs}ms audio in ${parts.length} parts, '
      '${clock.elapsedMilliseconds}ms after stop',
    );
    return _keep(transcript, audioMs, app);
  }

  /// Applies the dictionary to [transcript] and adds it to History.
  Future<Map<String, Object>> _keep(String transcript, int audioMs, String? app) async {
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
    try {
      await history.add(item);
    } on FileSystemException {
      // A full disk must not cost the dictation, so the text still goes to the field. The
      // bubble must not say that History kept it.
      return {'id': item.id, 'text': text, 'saved': false};
    }
    return {'id': item.id, 'text': text};
  }

  /// Drops the recording and every transcription that started before now.
  void cancel() {
    final dictation = _dictation;
    _dictation = null;
    dictation?.engine?.cancel(dictation.session);
    _recording = null;
    _cancelledThrough = _jobs;
    _model?.abort();
  }

  /// Queues the part of [recording] from its last cut to [end]. Silent parts and scraps under
  /// a quarter second are skipped, except a last part that would leave the recording with none.
  void _addPart(_Recording recording, int end, {bool last = false}) {
    final start = recording.partStart;
    recording.partStart = end;
    final speech = recording.levels.speech(start, end);
    final (from, to) = speech ?? (start, end);
    final keep = speech != null && to - from >= sampleRate ~/ 4;
    if (!keep && !(last && recording.parts.isEmpty)) return;
    final pcm = recording.copy(from, to);
    final part = _enqueue((job) => _transcribe(job, recording, pcm));
    // finish reports a failed part; until then, nothing else should.
    part.ignore();
    recording.parts.add(part);
  }

  Future<String> _transcribe(int job, _Recording recording, Float32List pcm) async {
    final config = settings.settings;
    final model = _currentModel();
    if (model is! WhisperModel) {
      throw PlatformException(code: 'model', message: 'Open PickScribe and download a model.');
    }
    final whisper = await _load(models.fileOf(model).path);
    if (job <= _cancelledThrough) throw _cancelled();
    whisper.clearAbort();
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
        threads: recording.threads,
        beamSize: config.beamSize,
      );
    } on WhisperCancelled {
      throw _cancelled();
    } on WhisperException catch (error) {
      throw PlatformException(code: 'whisper', message: error.message);
    }
    final text = transcription.text;
    if (text.isEmpty) return text;
    // The end of the text so far, so the next part continues the sentence.
    recording.context = text.substring(max(0, text.length - 200));
    return text;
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

  // Whisper and the streaming model together would hold about 2 GB.
  void _freeWhisper() {
    // Not through _enqueue, so a cancel cannot skip it.
    _queue = _queue.then((_) {
      _model?.dispose();
      _model = null;
      _loadedPath = null;
    });
  }

  void _beginLive(int session, String dir) {
    _freeWhisper();
    final dictation = _dictation = _LiveDictation(session);
    dictation.ready = _liveAt(dir).then((engine) {
      if (_dictation == dictation) {
        dictation.attach(engine, liveLanguage(settings.settings.languages));
      }
      return engine;
    });
    // finish reports a failed load; until then, nothing else should.
    dictation.ready.ignore();
  }

  /// The streaming engine for the model in [dir], loading it on first use.
  Future<LiveTranscriber> _liveAt(String dir) {
    final live = _live;
    if (live != null && _livePath == dir) return live;
    _freeLive();
    final loading = _live = _loadLive(dir).then((engine) {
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

  void _freeLive() {
    final live = _live;
    _live = null;
    _livePath = null;
    live?.then((engine) => engine.dispose(), onError: (Object _) {}).ignore();
  }

  void _showPartial(LivePartial partial) {
    final dictation = _dictation;
    if (dictation == null || dictation.session != partial.session) return;
    dictation.firstPartialMs ??= dictation.clock.elapsedMilliseconds;
    // The caption shows the spellings that the field will get.
    final text = dictionary.dictionary.apply(partial.text);
    pipelineChannel.invokeMethod('partial', {
      'session': partial.session,
      'text': text.substring(max(0, text.length - 200)),
    }).ignore();
  }

  Future<Map<String, Object>> _finishLive(
    _LiveDictation dictation,
    Float32List pcm, {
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
      // The next dictation loads the model again.
      _freeLive();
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
    return _keep(transcript, audioMs, app);
  }

  Future<Transcriber> _load(String path) async {
    if (_loadedPath != path) {
      _model?.dispose();
      _model = null;
      _loadedPath = null;
      _model = await _loadModel(path);
      _loadedPath = path;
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
  _Recording(this.session, this.threads);

  final int session;
  final int threads;
  final levels = SpeechLevels();
  final parts = <Future<String>>[];
  Float32List _audio = Float32List(30 * sampleRate);
  int length = 0;

  /// Where the next part starts.
  int partStart = 0;

  String context = '';

  void add(Float32List pcm) {
    if (length + pcm.length > _audio.length) {
      final grown = Float32List(max(_audio.length * 2, length + pcm.length));
      grown.setRange(0, length, _audio);
      _audio = grown;
    }
    _audio.setRange(length, length + pcm.length, pcm);
    length += pcm.length;
    levels.add(_audio, length);
  }

  Float32List copy(int start, int end) => Float32List.sublistView(_audio, start, end).sublist(0);
}
