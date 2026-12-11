import 'dart:async';
import 'dart:ffi';
import 'dart:isolate';
import 'dart:math';
import 'dart:typed_data';

import 'package:ffi/ffi.dart';

typedef _LoadNative = Pointer<Void> Function(Pointer<Utf8>);
typedef _UnloadNative = Void Function(Pointer<Void>);
typedef _Unload = void Function(Pointer<Void>);
typedef _TranscribeNative = Int32 Function(
  Pointer<Void>,
  Pointer<Float>,
  Int32,
  Pointer<Utf8>,
  Pointer<Utf8>,
  Int32,
  Int32,
  Pointer<Pointer<Utf8>>,
  Pointer<Pointer<Utf8>>,
);
typedef _Transcribe = int Function(
  Pointer<Void>,
  Pointer<Float>,
  int,
  Pointer<Utf8>,
  Pointer<Utf8>,
  int,
  int,
  Pointer<Pointer<Utf8>>,
  Pointer<Pointer<Utf8>>,
);
typedef _FreeStringNative = Void Function(Pointer<Utf8>);
typedef _FreeString = void Function(Pointer<Utf8>);
typedef _SetAbortNative = Void Function(Pointer<Void>, Int32);
typedef _SetAbort = void Function(Pointer<Void>, int);
typedef _SupportedNative = Int32 Function();
typedef _Supported = int Function();
typedef _BigCoresNative = Int32 Function();
typedef _BigCores = int Function();

DynamicLibrary _open() => DynamicLibrary.open('libpickscribe_whisper.so');

final _setAbort = _open().lookupFunction<_SetAbortNative, _SetAbort>('ps_set_abort');

/// How many big cores the calling thread may run on, or 0 when the system does not say.
int bigCores() => _open().lookupFunction<_BigCoresNative, _BigCores>('ps_big_cores')();

/// The Whisper thread count for the [setting], the [bigCores] the app may use, and the
/// thermal status from Android's PowerManager. More threads than big cores, or more than 3
/// on a hot phone, made Whisper slower: 3 threads took 30 s, 4 took 37 s, and 6 took 79 s
/// for the same clip on a throttled Galaxy Z Fold 6.
int whisperThreads(int setting, {required int bigCores, required int thermal}) {
  var threads = bigCores > 0 ? min(setting, bigCores) : setting;
  // 2 is THERMAL_STATUS_MODERATE.
  if (thermal >= 2) threads = min(threads, 3);
  return max(threads, 1);
}

/// Keeps one copy of a phrase of three or more words that comes again right after itself.
/// On a short part, Whisper can loop and write the same sentence several times, even after
/// its fallbacks. Case and punctuation do not count when phrases are compared. Whisper also
/// writes "..." for a pause, often many times in a row, so a word of only dots goes too.
String dropRepeats(String text) {
  final all = text.split(RegExp(r'\s+')).where((word) => word.isNotEmpty).toList();
  final words = all.where((word) => !_dots.hasMatch(word)).toList();
  final keys = words.map(_wordKey).toList();
  var changed = words.length < all.length;
  var found = true;
  while (found) {
    found = false;
    for (var length = words.length ~/ 2; length >= 3 && !found; length--) {
      for (var start = 0; start + 2 * length <= keys.length; start++) {
        // A block that is itself a short repeat, such as "não, não, não", is real speech.
        if (_period(keys, start, length) >= 3 && _sameRun(keys, start, start + length, length)) {
          words.removeRange(start + length, start + 2 * length);
          keys.removeRange(start + length, start + 2 * length);
          changed = found = true;
          break;
        }
      }
    }
  }
  return changed ? words.join(' ') : text;
}

final _dots = RegExp(r'^[.…]+$');

// Punctuation and quotes around a word. A sign or a decimal point before a number stays.
final _wordEdges = RegExp(r"""^(?:[;:!?…"'“”‘’«»()\[\]]|[.,](?!\d))+|[.,;:!?…"'“”‘’«»()\[\]]+$""");

String _wordKey(String word) => word.toLowerCase().replaceAll(_wordEdges, '');

// The length of the shortest unit that the words from [start] repeat.
int _period(List<String> keys, int start, int length) {
  for (var period = 1; period < length; period++) {
    if (length % period == 0 && _sameRun(keys, start, start + period, length - period)) {
      return period;
    }
  }
  return length;
}

bool _sameRun(List<String> keys, int a, int b, int length) {
  for (var i = 0; i < length; i++) {
    if (keys[a + i] != keys[b + i]) return false;
  }
  return true;
}

/// What `ps_transcribe` returns after an abort.
const _cancelled = 5;

class Transcription {
  const Transcription(this.text, this.language);

  final String text;
  final String language;
}

/// Thrown by [Whisper.transcribe] after [Whisper.abort].
class WhisperCancelled implements Exception {
  const WhisperCancelled();
}

class WhisperException implements Exception {
  const WhisperException(this.message);

  final String message;

  @override
  String toString() => message;
}

/// What the pipeline needs from a loaded speech model, so tests can stand in for Whisper.
abstract interface class Transcriber {
  Future<Transcription> transcribe(
    Float32List pcm, {
    required List<String> languages,
    String prompt,
    int threads,
    int beamSize,
  });

  void abort();

  void clearAbort();

  /// Frees the model. Completes when it has left memory.
  Future<void> dispose();
}

/// A loaded Whisper model. Calls block for seconds, so the model lives on one long-lived
/// worker isolate that exits when [dispose] frees it, avoiding per-part isolate spawn overhead
/// and repeated native symbol lookups.
class Whisper implements Transcriber {
  Whisper._(this._address, this._replies, Stream<Object?> messages, this._inbox) {
    messages.listen(_receive);
  }

  final int _address;
  final ReceivePort _replies;
  final SendPort _inbox;
  final _gone = Completer<void>();
  Completer<Transcription>? _pending;
  bool _disposed = false;
  bool _exited = false;

  static Future<Whisper> load(String modelPath) async {
    final supported = _open().lookupFunction<_SupportedNative, _Supported>('ps_supported');
    if (supported() == 0) {
      throw const WhisperException('This phone\'s processor is too old for on-device Whisper.');
    }
    final replies = ReceivePort();
    final port = replies.sendPort;
    final ready = Completer<(int, SendPort)>();
    final stream = replies.asBroadcastStream();
    final boot = stream.listen((message) {
      if (ready.isCompleted) return;
      switch (message) {
        case ('loaded', final int address, final SendPort inbox):
          ready.complete((address, inbox));
        case ('failed', final String error):
          ready.completeError(WhisperException(error));
        case null || [_, _]:
          ready.completeError(const WhisperException('The Whisper worker stopped.'));
      }
    });
    await Isolate.spawn(
      _whisperWorker,
      (port, modelPath),
      debugName: 'pickscribe-whisper',
      onExit: port,
      onError: port,
    );
    final (int address, SendPort inbox) loaded;
    try {
      loaded = await ready.future;
    } catch (_) {
      await boot.cancel();
      replies.close();
      rethrow;
    }
    await boot.cancel();
    return Whisper._(loaded.$1, replies, stream, loaded.$2);
  }

  /// Stops the transcription in progress, which then throws [WhisperCancelled]. Call
  /// [clearAbort] before the next one.
  @override
  void abort() {
    if (!_disposed) _setAbort(Pointer.fromAddress(_address), 1);
  }

  @override
  void clearAbort() {
    if (!_disposed) _setAbort(Pointer.fromAddress(_address), 0);
  }

  /// Transcribes 16 kHz mono audio. With more than one language, the most likely of them
  /// wins. A beam size of 1 decodes greedily, which is faster. Calls must not overlap, since
  /// they share the model's state.
  @override
  Future<Transcription> transcribe(
    Float32List pcm, {
    required List<String> languages,
    String prompt = '',
    int threads = 6,
    int beamSize = 5,
  }) {
    if (_disposed || _exited) {
      return Future.error(const WhisperException('The Whisper model is closed.'));
    }
    final done = _pending = Completer<Transcription>();
    final audio = TransferableTypedData.fromList([pcm]);
    _inbox.send(('transcribe', audio, pcm.length, languages.join(','), prompt, threads, beamSize));
    return done.future;
  }

  /// Runs on the worker isolate, because closing the NPU session waits up to a second for the
  /// NPU's thread.
  @override
  Future<void> dispose() {
    if (_disposed) return _gone.future;
    _disposed = true;
    if (!_exited) _inbox.send(('dispose',));
    _failPending(const WhisperCancelled());
    return _gone.future;
  }

  void _receive(Object? message) {
    if (message == null) {
      _exited = true;
      _replies.close();
      _failPending(const WhisperException('The Whisper worker stopped.'));
      if (!_gone.isCompleted) _gone.complete();
      return;
    }
    switch (message) {
      case ('result', final String text, final String language):
        final done = _pending;
        _pending = null;
        done?.complete(Transcription(text, language));
      case ('cancelled',):
        final done = _pending;
        _pending = null;
        done?.completeError(const WhisperCancelled());
      case ('error', final String error):
        final done = _pending;
        _pending = null;
        done?.completeError(WhisperException(error));
      case [_, _]:
        _exited = true;
        _failPending(const WhisperException('The Whisper worker stopped.'));
    }
  }

  void _failPending(Object error) {
    final done = _pending;
    _pending = null;
    if (done != null && !done.isCompleted) done.completeError(error);
  }
}

void _whisperWorker((SendPort, String) setup) {
  final (out, modelPath) = setup;
  final library = _open();
  final load = library.lookupFunction<_LoadNative, _LoadNative>('ps_load');
  final unload = library.lookupFunction<_UnloadNative, _Unload>('ps_unload');
  final transcribe = library.lookupFunction<_TranscribeNative, _Transcribe>('ps_transcribe');
  final freeString = library.lookupFunction<_FreeStringNative, _FreeString>('ps_free_string');

  final path = modelPath.toNativeUtf8();
  final Pointer<Void> model;
  try {
    model = load(path);
  } finally {
    malloc.free(path);
  }
  if (model == nullptr) {
    out.send(('failed', 'Cannot load the model at $modelPath'));
    return;
  }

  final inbox = ReceivePort();
  out.send(('loaded', model.address, inbox.sendPort));
  inbox.listen((message) {
    switch (message) {
      case (
        'transcribe',
        final TransferableTypedData audio,
        final int length,
        final String codesText,
        final String prompt,
        final int threads,
        final int beamSize,
      ):
        final pcm = audio.materialize().asFloat32List(0, length);
        final samples = malloc<Float>(length);
        final codes = codesText.toNativeUtf8();
        final glossary = prompt.toNativeUtf8();
        final outText = malloc<Pointer<Utf8>>();
        final outLanguage = malloc<Pointer<Utf8>>();
        try {
          samples.asTypedList(length).setAll(0, pcm);
          final status = transcribe(
            model,
            samples,
            length,
            codes,
            glossary,
            threads,
            beamSize,
            outText,
            outLanguage,
          );
          if (status == _cancelled) {
            out.send(('cancelled',));
          } else if (status != 0) {
            out.send(('error', 'Transcription failed with code $status'));
          } else {
            final text = outText.value.toDartString().trim();
            freeString(outText.value);
            out.send(('result', text, outLanguage.value.toDartString()));
          }
        } finally {
          malloc.free(samples);
          malloc.free(codes);
          malloc.free(glossary);
          malloc.free(outText);
          malloc.free(outLanguage);
        }
      case ('dispose',):
        inbox.close();
        unload(model);
    }
  });
}
