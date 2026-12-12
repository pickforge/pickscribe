import 'dart:convert';
import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:pickforge_lalia/models.dart';
import 'package:pickforge_lalia/settings.dart';

void main() {
  late Directory dir;
  late ModelManager manager;

  setUp(() async {
    dir = await Directory.systemTemp.createTemp('models');
    manager = ModelManager(dir);
  });
  tearDown(() => dir.delete(recursive: true));

  test('Whisper files keep their paths and ids', () {
    for (final model in models.whereType<WhisperModel>()) {
      expect(manager.fileOf(model).path, '${dir.path}/models/${model.file}');
      expect(model.id, model.file);
      expect(modelById(model.file), model);
    }
  });

  test('settings from before streaming still load', () async {
    await File('${dir.path}/transcription.json')
        .writeAsString('{"model":"ggml-large-v3-turbo-q8_0.bin","languages":["pt"],"threads":6}');
    final store = SettingsStore(dir);
    await store.load();
    expect(modelById(store.settings.model), isA<WhisperModel>());
    expect(store.settings.languages, ['pt']);
  });

  test('a partial file from a killed download is removed at start', () {
    final folder = manager.dirOf(nemotron)..createSync();
    final part = File('${folder.path}/encoder.int8.onnx.part')..writeAsStringSync('half');
    final kept = File('${folder.path}/tokens.txt')..writeAsStringSync('tokens');
    ModelManager(dir);
    expect(part.existsSync(), isFalse);
    expect(kept.existsSync(), isTrue);
  });

  test('Whisper Large Turbo is recommended and the streaming model is listed first', () {
    expect(recommendedModel, largeTurbo);
    expect(models.first, nemotron);
    expect(modelById('nemotron-3.5-streaming-560ms-int8'), nemotron);
    expect(nemotron.bytes, 682215356);
  });

  test('a streaming model is downloaded only with every file', () async {
    final folder = manager.dirOf(nemotron)..createSync();
    expect(folder.path, '${dir.path}/models/nemotron-3.5-streaming-560ms-int8');
    for (final file in nemotron.files.skip(1)) {
      File('${folder.path}/${file.name}').writeAsStringSync('x');
    }
    expect(manager.isDownloaded(nemotron), isFalse);
    File('${folder.path}/${nemotron.files.first.name}').writeAsStringSync('x');
    expect(manager.isDownloaded(nemotron), isTrue);
    await manager.delete(nemotron);
    expect(folder.existsSync(), isFalse);
    expect(manager.isDownloaded(nemotron), isFalse);
  });

  group('download', () {
    late HttpServer server;
    final requested = <String>[];
    final served = {'a.txt': utf8.encode('first'), 'b.onnx': utf8.encode('second file')};

    setUp(() async {
      requested.clear();
      server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
      server.listen((request) {
        final name = request.uri.pathSegments.last;
        requested.add(name);
        request.response
          ..add(served[name]!)
          ..close();
      });
    });
    tearDown(() => server.close(force: true));

    StreamingModel model({String? badHash}) => StreamingModel(
      'test-model',
      'Test',
      base: 'http://127.0.0.1:${server.port}/files',
      files: [
        for (final MapEntry(key: name, value: bytes) in served.entries)
          ModelFile(
            name,
            bytes.length,
            name == 'b.onnx' && badHash != null ? badHash : '${sha256.convert(bytes)}',
          ),
      ],
      speed: 1,
      accuracy: 1,
    );

    test('resumes with the missing files only', () async {
      final streaming = model();
      final folder = manager.dirOf(streaming)..createSync();
      File('${folder.path}/a.txt').writeAsStringSync('first');
      expect(await manager.download(streaming), isTrue);
      expect(requested, ['b.onnx']);
      expect(File('${folder.path}/b.onnx').readAsStringSync(), 'second file');
      expect(manager.isDownloaded(streaming), isTrue);
      expect(folder.listSync().map((entry) => entry.path.split('/').last).toSet(), {
        'a.txt',
        'b.onnx',
      });
    });

    test('a kept file that no longer passes its check is downloaded again', () async {
      final streaming = model();
      final folder = manager.dirOf(streaming)..createSync();
      File('${folder.path}/a.txt').writeAsStringSync('wrong');
      expect(await manager.download(streaming), isTrue);
      expect(requested, ['a.txt', 'b.onnx']);
      expect(File('${folder.path}/a.txt').readAsStringSync(), 'first');
    });

    test('a file that fails its check never takes its final name', () async {
      final streaming = model(badHash: '0' * 64);
      expect(await manager.download(streaming), isFalse);
      expect(manager.errorOf(streaming), contains('SHA-256'));
      final folder = manager.dirOf(streaming);
      expect(File('${folder.path}/a.txt').existsSync(), isTrue);
      expect(File('${folder.path}/b.onnx').existsSync(), isFalse);
      expect(File('${folder.path}/b.onnx.part').existsSync(), isFalse);
      expect(manager.isDownloaded(streaming), isFalse);
    });
  });
}
