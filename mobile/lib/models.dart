import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:flutter/foundation.dart';

/// A speech model the app can download: one Whisper file, or a streaming model's folder.
@immutable
sealed class SpeechModel {
  const SpeechModel({required this.name, required this.speed, required this.accuracy});

  /// What `settings.model` stores.
  String get id;

  final String name;

  /// Relative ratings from 1 to 5, for the model list.
  final int speed;
  final int accuracy;

  int get bytes;

  String get size =>
      bytes >= 1e9 ? '${(bytes / 1e9).toStringAsFixed(1)} GB' : '${(bytes / 1e6).round()} MB';
}

/// A multilingual Whisper model from the whisper.cpp repository on Hugging Face.
class WhisperModel extends SpeechModel {
  const WhisperModel(
    this.file,
    String name,
    this.bytes,
    this.sha256, {
    required super.speed,
    required super.accuracy,
  }) : super(name: name);

  final String file;
  @override
  final int bytes;
  final String sha256;

  @override
  String get id => file;

  Uri get url => Uri.parse('https://huggingface.co/ggerganov/whisper.cpp/resolve/main/$file');
}

/// One file of a [StreamingModel].
@immutable
class ModelFile {
  const ModelFile(this.name, this.bytes, this.sha256);

  final String name;
  final int bytes;
  final String sha256;
}

/// A sherpa-onnx streaming transducer, whose files share a folder named after its id.
class StreamingModel extends SpeechModel {
  const StreamingModel(
    this.id,
    String name, {
    required this.base,
    required this.files,
    required super.speed,
    required super.accuracy,
  }) : super(name: name);

  @override
  final String id;

  /// The URL each file name is added to.
  final String base;
  final List<ModelFile> files;

  @override
  int get bytes => files.fold(0, (sum, file) => sum + file.bytes);

  Uri urlOf(ModelFile file) => Uri.parse('$base/${file.name}');
}

/// NVIDIA Nemotron 3.5 ASR streaming 0.6b with 560 ms chunks, exported by sherpa-onnx. It
/// writes punctuation and capitals, and transcribes while the user speaks.
const nemotron = StreamingModel(
  'nemotron-3.5-streaming-560ms-int8',
  'Nemotron Streaming',
  base: 'https://huggingface.co/csukuangfj2/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11/resolve/ab43d895f5985b1bbab8b6eac8607fcdc05343f3',
  files: [
    ModelFile(
      'tokens.txt',
      131440,
      '729cc103155bafa785f9cd45746cd41cabe97eab7182fc04d594129587958f8a',
    ),
    ModelFile(
      'decoder.int8.onnx',
      14978075,
      '19f9c98fc6d0a2c33a65a43b36fdb2e914c26c0aa9764be3aebc502a1e982fb0',
    ),
    ModelFile(
      'joiner.int8.onnx',
      9504438,
      '4101c7c679a0bc30483794b27a059e34e79232aa2068d78d51231a22c8b0d7ce',
    ),
    ModelFile(
      'encoder.int8.onnx',
      657601403,
      '012e9321373af99021415e0b0eb3ec827b4be3153be6f30d9b448fe65e896e68',
    ),
  ],
  speed: 5,
  accuracy: 4,
);

const models = <SpeechModel>[
  nemotron,
  WhisperModel(
    'ggml-base.bin',
    'Base',
    147951465,
    '60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe',
    speed: 5,
    accuracy: 2,
  ),
  WhisperModel(
    'ggml-small-q5_1.bin',
    'Small',
    190085487,
    'ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb',
    speed: 4,
    accuracy: 3,
  ),
  WhisperModel(
    'ggml-medium-q5_0.bin',
    'Medium',
    539212467,
    '19fea4b380c3a618ec4723c3eef2eb785ffba0d0538cf43f8f235e7b3b34220f',
    speed: 2,
    accuracy: 4,
  ),
  WhisperModel(
    'ggml-large-v3-turbo-q5_0.bin',
    'Large Turbo',
    574041195,
    '394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2',
    speed: 1,
    accuracy: 5,
  ),
  largeTurbo,
];

/// Whisper Large Turbo, 8-bit, the most accurate model here.
const largeTurbo = WhisperModel(
  'ggml-large-v3-turbo-q8_0.bin',
  'Large Turbo, 8-bit',
  874188075,
  '317eb69c11673c9de1e1f0d459b253999804ec71ac4c23c17ecf5fbe24e259a1',
  speed: 3,
  accuracy: 5,
);

/// The model new installs download first. Nemotron is faster on a hot phone, but it got
/// many technical terms, English words, and question marks wrong in real dictation.
const SpeechModel recommendedModel = largeTurbo;

SpeechModel? modelById(String? id) {
  for (final model in models) {
    if (model.id == id) return model;
  }
  return null;
}

/// Downloads, checks, and deletes models in the app's private `models` folder. Downloads keep
/// going when the screen closes, because the engine outlives it.
class ModelManager extends ChangeNotifier {
  ModelManager(Directory support) : dir = Directory('${support.path}/models') {
    dir.createSync(recursive: true);
    // A download that the system killed leaves its partial file behind.
    try {
      for (final entry in dir.listSync(recursive: true)) {
        if (entry is File && entry.path.endsWith('.part')) entry.deleteSync();
      }
    } on FileSystemException {
      // The next download of that model writes over the file.
    }
  }

  final Directory dir;
  final _progress = <String, double>{};
  final _clients = <String, HttpClient>{};
  final _errors = <String, String>{};

  /// Where a Whisper model's file lives.
  File fileOf(WhisperModel model) => File('${dir.path}/${model.file}');

  /// Where a streaming model's files live.
  Directory dirOf(StreamingModel model) => Directory('${dir.path}/${model.id}');

  bool isDownloaded(SpeechModel model) => _files(model).every((file) => file.$1.existsSync());

  /// From 0 to 1 while downloading, otherwise null.
  double? progressOf(SpeechModel model) => _progress[model.id];

  String? errorOf(SpeechModel model) => _errors[model.id];

  // Each file with its URL, size, and SHA-256.
  List<(File, Uri, int, String)> _files(SpeechModel model) => switch (model) {
    WhisperModel() => [(fileOf(model), model.url, model.bytes, model.sha256)],
    StreamingModel() => [
      for (final file in model.files)
        (File('${dirOf(model).path}/${file.name}'), model.urlOf(file), file.bytes, file.sha256),
    ],
  };

  /// Downloads the files of [model] that are missing, and checks each one's SHA-256 before it
  /// takes its final name, so a partial or tampered download is never loaded. Files that
  /// finished before an interrupted download are kept when they still pass the check.
  /// Returns false when it failed or stopped.
  Future<bool> download(SpeechModel model) async {
    if (isDownloaded(model) || _progress.containsKey(model.id)) return true;
    final files = _files(model);
    final client = HttpClient();
    _clients[model.id] = client;
    _errors.remove(model.id);
    _progress[model.id] = 0;
    notifyListeners();
    File? part;
    try {
      if (model is StreamingModel) await dirOf(model).create(recursive: true);
      var done = 0;
      var shown = 0.0;
      for (final (file, url, bytes, hash) in files) {
        if (await file.exists()) {
          if (await _hashOf(file) == hash) {
            done += bytes;
            continue;
          }
          await file.delete();
        }
        part = File('${file.path}.part');
        await _fetch(client, url, part, hash, (received) {
          final progress = (done + received) / model.bytes;
          if (progress - shown >= 0.005) {
            shown = progress;
            _progress[model.id] = progress;
            notifyListeners();
          }
        });
        await part.rename(file.path);
        part = null;
        done += bytes;
      }
      return true;
    } catch (error) {
      if (_clients.containsKey(model.id)) _errors[model.id] = _describe(error);
      if (part != null && await part.exists()) await part.delete();
      return false;
    } finally {
      _clients.remove(model.id)?.close(force: true);
      _progress.remove(model.id);
      notifyListeners();
    }
  }

  static Future<String> _hashOf(File file) async {
    final digest = _DigestSink();
    final hasher = sha256.startChunkedConversion(digest);
    await file.openRead().forEach(hasher.add);
    hasher.close();
    return digest.value.toString();
  }

  // Writes [url] to [part] and throws unless its SHA-256 is [hash].
  static Future<void> _fetch(
    HttpClient client,
    Uri url,
    File part,
    String hash,
    void Function(int received) onProgress,
  ) async {
    final response = await (await client.getUrl(url)).close();
    if (response.statusCode != HttpStatus.ok) {
      throw HttpException('HTTP ${response.statusCode}', uri: url);
    }
    final sink = part.openWrite();
    final digest = _DigestSink();
    final hasher = sha256.startChunkedConversion(digest);
    var received = 0;
    try {
      await for (final chunk in response) {
        sink.add(chunk);
        hasher.add(chunk);
        received += chunk.length;
        onProgress(received);
      }
    } finally {
      await sink.close();
    }
    hasher.close();
    if (digest.value.toString() != hash) {
      throw const FileSystemException('The download failed its SHA-256 check');
    }
  }

  void cancel(SpeechModel model) {
    // Removing the client first marks the failure that follows as a cancel, not an error.
    _clients.remove(model.id)?.close(force: true);
  }

  Future<void> delete(SpeechModel model) async {
    switch (model) {
      case WhisperModel():
        final file = fileOf(model);
        if (await file.exists()) await file.delete();
      case StreamingModel():
        final folder = dirOf(model);
        if (await folder.exists()) await folder.delete(recursive: true);
    }
    notifyListeners();
  }

  static String _describe(Object error) => switch (error) {
    SocketException() => 'No connection. Try again on Wi-Fi.',
    HttpException(:final message) => 'The server answered $message.',
    FileSystemException(:final message) => '$message.',
    _ => 'The download failed.',
  };
}

class _DigestSink implements Sink<Digest> {
  late Digest value;

  @override
  void add(Digest data) => value = data;

  @override
  void close() {}
}
