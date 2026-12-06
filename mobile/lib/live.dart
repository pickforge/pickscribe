import 'dart:async';
import 'dart:isolate';
import 'dart:typed_data';

import 'package:sherpa_onnx/sherpa_onnx.dart' as sherpa;

/// The text of [session] so far.
typedef LivePartial = ({int session, String text});

/// What the pipeline needs from a streaming speech model, so tests can stand in for it.
/// Calls for one session arrive in order: start, audio, then finish or cancel.
abstract interface class LiveTranscriber {
  /// The text so far, each time it changes.
  Stream<LivePartial> get partials;

  /// Starts a new stream. [language] is a code or `auto`.
  void start(int session, String language);

  void audio(int session, Float32List pcm);

  /// Ends the stream and returns its text. Throws [LiveCancelled] after [cancel].
  Future<String> finish(int session);

  void cancel(int session);

  /// Frees the model. Completes when its memory is free.
  Future<void> dispose();
}

class LiveCancelled implements Exception {
  const LiveCancelled();
}

class LiveException implements Exception {
  const LiveException(this.message);

  final String message;

  @override
  String toString() => message;
}

/// The engine language for the configured languages: the one code, or detection for several.
String liveLanguage(List<String> languages) => languages.length == 1 ? languages.single : 'auto';

final _spaces = RegExp(r'\s+');

/// The model writes two spaces after a period, and a stray space at the start.
String cleanLiveText(String text) => text.replaceAll(_spaces, ' ').trim();

/// A streaming model loaded through sherpa-onnx. The recognizer lives on one long-lived
/// isolate, so the model stays loaded between dictations and decoding never blocks the main
/// isolate, which also serves the screens and the bubble's channel.
class LiveEngine implements LiveTranscriber {
  LiveEngine._(this._replies) {
    _replies.listen(_receive);
  }

  final ReceivePort _replies;
  final _loaded = Completer<void>();
  late SendPort _inbox;
  bool _exited = false;
  bool _disposed = false;
  final _gone = Completer<void>();
  final _partials = StreamController<LivePartial>.broadcast(sync: true);
  final _finishing = <int, Completer<String>>{};

  /// Loads the model in [dir] on a new isolate. The files keep their names from the model's
  /// repository.
  static Future<LiveEngine> load(String dir) async {
    final engine = LiveEngine._(ReceivePort());
    final port = engine._replies.sendPort;
    // An uncaught error ends the isolate without a reply, so its exit fails what waits.
    await Isolate.spawn(
      _work,
      (port, dir),
      debugName: 'pickscribe-live',
      onExit: port,
      onError: port,
    );
    try {
      await engine._loaded.future;
    } catch (_) {
      engine._replies.close();
      rethrow;
    }
    return engine;
  }

  @override
  Stream<LivePartial> get partials => _partials.stream;

  @override
  void start(int session, String language) => _inbox.send(('start', session, language));

  @override
  void audio(int session, Float32List pcm) => _inbox.send(('audio', session, pcm));

  @override
  Future<String> finish(int session) {
    if (_exited) return Future.error(const LiveException('The speech model stopped.'));
    final done = _finishing[session] = Completer<String>();
    _inbox.send(('finish', session));
    return done.future;
  }

  @override
  void cancel(int session) {
    _inbox.send(('cancel', session));
    _finishing.remove(session)?.completeError(const LiveCancelled());
  }

  /// Frees the model. The isolate ends once it has handled the messages before this one,
  /// and its exit completes the result.
  @override
  Future<void> dispose() {
    if (_disposed) return _gone.future;
    _disposed = true;
    // An isolate that already ended gets no message, and its exit is known.
    if (!_exited) _inbox.send(('dispose',));
    // A finish after this point fails at once, since its reply is dropped.
    _exited = true;
    for (final done in _finishing.values) {
      done.completeError(const LiveCancelled());
    }
    _finishing.clear();
    _partials.close();
    return _gone.future;
  }

  void _receive(Object? message) {
    if (message == null) {
      // The isolate ended, so the model's memory is free.
      _replies.close();
      _gone.complete();
    }
    if (_disposed) return;
    switch (message) {
      case SendPort inbox:
        _inbox = inbox;
      case ('loaded',):
        _loaded.complete();
      case ('failed', final String error):
        _loaded.completeError(LiveException(error));
      case ('partial', final int session, final String text):
        if (!_partials.isClosed) _partials.add((session: session, text: text));
      case ('final', final int session, final String text):
        _finishing.remove(session)?.complete(text);
      case ('cancelled', final int session):
        _finishing.remove(session)?.completeError(const LiveCancelled());
      case ('error', final int session, final String error):
        _finishing.remove(session)?.completeError(LiveException(error));
      case null || [_, _]:
        _exited = true;
        const stopped = LiveException('The speech model stopped.');
        if (!_loaded.isCompleted) _loaded.completeError(stopped);
        for (final done in _finishing.values) {
          done.completeError(stopped);
        }
        _finishing.clear();
    }
  }
}

const _rate = 16000;

/// One dictation in a streaming recognizer, so tests can stand in for sherpa-onnx.
abstract interface class LiveStream {
  /// Adds audio. Returns the text so far when a whole chunk was decoded, otherwise null.
  String? add(Float32List pcm);

  /// Decodes what is left and returns the whole text.
  String end();

  void free();
}

class _SherpaStream implements LiveStream {
  _SherpaStream(this._recognizer, String language)
    : _stream = _recognizer.createStream()..setOption(key: 'language', value: language);

  final sherpa.OnlineRecognizer _recognizer;
  final sherpa.OnlineStream _stream;

  @override
  String? add(Float32List pcm) {
    _stream.acceptWaveform(samples: pcm, sampleRate: _rate);
    return _recognizer.isReady(_stream) ? _decode() : null;
  }

  @override
  String end() {
    // Zeros after the speech let the last chunk through the encoder.
    _stream
      ..acceptWaveform(samples: Float32List(_rate * 8 ~/ 10), sampleRate: _rate)
      ..inputFinished();
    return _decode();
  }

  String _decode() {
    while (_recognizer.isReady(_stream)) {
      _recognizer.decode(_stream);
    }
    return cleanLiveText(_recognizer.getResult(_stream).text);
  }

  @override
  void free() => _stream.free();
}

/// Runs on the engine's isolate. Messages arrive in order.
void _work((SendPort, String) setup) {
  final (out, dir) = setup;
  final inbox = ReceivePort();
  out.send(inbox.sendPort);
  final sherpa.OnlineRecognizer recognizer;
  try {
    sherpa.initBindings();
    recognizer = sherpa.OnlineRecognizer(
      sherpa.OnlineRecognizerConfig(
        model: sherpa.OnlineModelConfig(
          transducer: sherpa.OnlineTransducerModelConfig(
            encoder: '$dir/encoder.int8.onnx',
            decoder: '$dir/decoder.int8.onnx',
            joiner: '$dir/joiner.int8.onnx',
          ),
          tokens: '$dir/tokens.txt',
          // More threads gave no gain on a Galaxy Z Fold 6.
          numThreads: 2,
          debug: false,
        ),
        // A dictation ends at the stop tap, not at a pause.
        enableEndpoint: false,
      ),
    );
  } catch (error) {
    out.send(('failed', 'Cannot load the model: $error'));
    inbox.close();
    return;
  }
  out.send(('loaded',));
  inbox.listen(
    liveWorker(
      out.send,
      open: (language) => _SherpaStream(recognizer, language),
      close: () {
        // The port closes first, so the isolate ends even if the free fails.
        inbox.close();
        recognizer.free();
      },
    ),
  );
}

/// Handles the messages of [LiveEngine] for one recognizer and answers through [send].
/// [open] starts a stream in a language, and [close] frees the recognizer.
void Function(Object? message) liveWorker(
  void Function(Object reply) send, {
  required LiveStream Function(String language) open,
  required void Function() close,
}) {
  LiveStream? stream;
  int? session;
  var shown = '';
  // A stream that failed before its finish arrived, so that finish reports the error.
  int? failed;
  var failure = '';

  void drop() {
    stream?.free();
    stream = null;
    session = null;
  }

  return (message) {
    try {
      switch (message) {
        case ('start', final int id, final String language):
          drop();
          session = id;
          stream = open(language);
          shown = '';
        case ('audio', final int id, final Float32List pcm) when id == session:
          final text = stream!.add(pcm);
          if (text != null && text != shown) {
            shown = text;
            send(('partial', id, text));
          }
        case ('finish', final int id):
          if (id != session) {
            send(id == failed ? ('error', id, failure) : ('cancelled', id));
            return;
          }
          final text = stream!.end();
          drop();
          send(('final', id, text));
        case ('cancel', final int id) when id == session:
          drop();
        case ('dispose',):
          try {
            drop();
          } finally {
            close();
          }
      }
    } catch (error) {
      final id = session;
      drop();
      if (id == null) return;
      failed = id;
      failure = 'Transcription failed: $error';
      send(('error', id, failure));
    }
  };
}
