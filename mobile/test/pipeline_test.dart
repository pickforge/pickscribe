import 'dart:async';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:pickforge_lalia/dictionary.dart';
import 'package:pickforge_lalia/history.dart';
import 'package:pickforge_lalia/live.dart';
import 'package:pickforge_lalia/models.dart';
import 'package:pickforge_lalia/pipeline.dart';
import 'package:pickforge_lalia/settings.dart';
import 'package:pickforge_lalia/whisper.dart';

/// Answers each call with the next text and records what it was asked.
class FakeModel implements Transcriber {
  FakeModel(this.texts);

  final List<String> texts;
  final calls = <({int samples, List<String> languages, String prompt, int threads})>[];
  Completer<void>? gate;
  bool aborted = false;

  @override
  Future<Transcription> transcribe(
    Float32List pcm, {
    required List<String> languages,
    String prompt = '',
    int threads = 6,
    int beamSize = 1,
  }) async {
    calls.add((samples: pcm.length, languages: languages, prompt: prompt, threads: threads));
    await gate?.future;
    if (aborted) throw const WhisperCancelled();
    return Transcription(texts[calls.length - 1], 'pt');
  }

  @override
  void abort() => aborted = true;

  @override
  void clearAbort() => aborted = false;

  @override
  Future<void> dispose() async {}
}

/// Records each call and answers finish with [text], or waits for [gate] first.
class FakeLive implements LiveTranscriber {
  final calls = <String>[];
  final _partials = StreamController<LivePartial>.broadcast(sync: true);
  final _finishing = <int, Completer<String>>{};
  String text = '';
  Completer<void>? gate;
  Completer<void>? gone;
  bool disposed = false;

  void say(int session, String text) => _partials.add((session: session, text: text));

  @override
  Stream<LivePartial> get partials => _partials.stream;

  @override
  void start(int session, String language) => calls.add('start $session $language');

  @override
  void audio(int session, Float32List pcm) => calls.add('audio $session ${pcm.length}');

  @override
  Future<String> finish(int session) {
    calls.add('finish $session');
    final done = _finishing[session] = Completer<String>();
    (gate?.future ?? Future<void>.value()).then((_) {
      if (!done.isCompleted) done.complete(text);
    });
    return done.future;
  }

  @override
  void cancel(int session) {
    calls.add('cancel $session');
    _finishing.remove(session)?.completeError(const LiveCancelled());
  }

  @override
  Future<void> dispose() {
    disposed = true;
    return gone?.future ?? Future.value();
  }
}

/// Fails each write while [full], as a full disk does.
class FullHistory extends HistoryStore {
  FullHistory(super.dir);

  bool full = false;

  @override
  Future<void> add(HistoryItem item) {
    if (full) throw const FileSystemException('No space left on device');
    return super.add(item);
  }
}

final whisperModel = modelById('ggml-large-v3-turbo-q8_0.bin')! as WhisperModel;

Float32List tone(double seconds, {bool loud = true}) {
  final random = Random(1);
  return Float32List.fromList([
    for (var i = 0; i < seconds * sampleRate; i++)
      (loud ? 0.14 * sin(2 * pi * 220 * i / sampleRate) : 0) + (random.nextDouble() - 0.5) * 0.002,
  ]);
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  late Directory dir;
  late FullHistory history;
  late FakeModel model;
  late Pipeline pipeline;
  late SettingsStore settings;
  late DictionaryStore dictionary;
  late ModelManager models;
  var loads = 0;
  late FakeLive live;
  var liveLoads = 0;
  Completer<void>? liveLoaded;
  final partials = <Map<Object?, Object?>>[];

  setUp(() async {
    dir = await Directory.systemTemp.createTemp('pipeline');
    settings = SettingsStore(dir);
    await settings.load();
    models = ModelManager(dir);
    await models.fileOf(whisperModel).writeAsString('model');
    await settings.update(settings.settings.copyWith(model: whisperModel.file));
    dictionary = DictionaryStore(dir);
    await dictionary.load();
    history = FullHistory(dir);
    await history.load();
    loads = 0;
    live = FakeLive();
    liveLoads = 0;
    liveLoaded = null;
    partials.clear();
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(
      pipelineChannel,
      (call) async {
        if (call.method == 'partial') partials.add(call.arguments as Map<Object?, Object?>);
        return null;
      },
    );
    pipeline = Pipeline(
      models: models,
      settings: settings,
      dictionary: dictionary,
      history: history,
      loadModel: (_) async {
        loads++;
        return model;
      },
      loadLive: (_) async {
        liveLoads++;
        await liveLoaded?.future;
        return live;
      },
      countBigCores: () => 8,
    );
  });
  tearDown(() => dir.delete(recursive: true));

  Future<void> useStreaming({List<String> languages = const ['pt', 'en']}) async {
    final folder = models.dirOf(nemotron)..createSync();
    for (final file in nemotron.files) {
      File('${folder.path}/${file.name}').writeAsStringSync('model');
    }
    await settings.update(settings.settings.copyWith(model: nemotron.id, languages: languages));
  }

  // Feeds [audio] in 200 ms pieces.
  void stream(int session, Float32List audio) {
    for (var start = 0; start < audio.length; start += 3200) {
      pipeline.audio(
        session,
        Float32List.sublistView(audio, start, min(start + 3200, audio.length)),
      );
    }
  }

  test('a short dictation is one part, and the model loads while recording', () async {
    model = FakeModel(['Olá mundo.']);
    pipeline.begin(1);
    stream(1, tone(3));
    await pumpEventQueue();
    expect(loads, 1);
    final result = await pipeline.finish(1, tone(0.2));
    expect(result['text'], 'Olá mundo.');
    expect(model.calls, hasLength(1));
    expect(model.calls.single.languages, ['pt', 'en']);
    // History gets the text when the bubble has taken it.
    expect(history.items, isEmpty);
    expect(await pipeline.delivered(result['id']! as String, true), isTrue);
    expect(history.items.single.text, 'Olá mundo.');
    expect(history.items.single.delivered, isTrue);
    // A second report of the same result adds nothing.
    expect(await pipeline.delivered(result['id']! as String, true), isFalse);
    expect(history.items, hasLength(1));
  });

  test('text that could not be inserted is kept and marked', () async {
    model = FakeModel(['Sem campo.']);
    pipeline.begin(50);
    stream(50, tone(2));
    final result = await pipeline.finish(50, tone(0.2));
    expect(await pipeline.delivered(result['id']! as String, false), isTrue);
    final reloaded = HistoryStore(dir);
    await reloaded.load();
    expect(reloaded.items.single.text, 'Sem campo.');
    expect(reloaded.items.single.delivered, isFalse);
  });

  test('a full disk does not cost the dictation, and the bubble learns of it', () async {
    model = FakeModel(['Disco cheio.']);
    history.full = true;
    pipeline.begin(51);
    stream(51, tone(2));
    final result = await pipeline.finish(51, tone(0.2));
    expect(result['text'], 'Disco cheio.');
    expect(await pipeline.delivered(result['id']! as String, true), isFalse);
  });

  test('a long dictation is transcribed in parts while recording', () async {
    model = FakeModel(['Primeira parte.', 'segunda parte.']);
    pipeline.begin(2);
    stream(2, Float32List.fromList([...tone(7), ...tone(1, loud: false)]));
    await pumpEventQueue();
    // The first part went out at the pause, before the user stopped, and its text shows.
    expect(model.calls, hasLength(1));
    expect(partials, [
      {'session': 2, 'text': 'Primeira parte.'},
    ]);
    final result = await pipeline.finish(2, tone(3));
    expect(result['text'], 'Primeira parte. segunda parte.');
    expect(partials.last, {'session': 2, 'text': 'Primeira parte. segunda parte.'});
    // The second part picks its own language and continues the first part's text.
    expect(model.calls[1].languages, ['pt', 'en']);
    expect(model.calls[1].prompt, contains('Primeira parte.'));
  });

  test('a tail transcribed during the pause before the stop tap is the text', () async {
    model = FakeModel(['Pronto.']);
    pipeline.begin(60);
    stream(60, Float32List.fromList([...tone(3), ...tone(0.5, loud: false)]));
    await pumpEventQueue();
    // The tail went out in the pause, and its text shows.
    expect(model.calls, hasLength(1));
    expect(partials.last, {'session': 60, 'text': 'Pronto.'});
    final result = await pipeline.finish(60, tone(0.2, loud: false));
    expect(result['text'], 'Pronto.');
    expect(model.calls, hasLength(1));
  });

  test('speech after a tail stops it, and the stop tap hears it all', () async {
    model = FakeModel(['Meia frase.', 'Frase inteira.'])..gate = Completer();
    pipeline.begin(61);
    stream(61, Float32List.fromList([...tone(3), ...tone(0.5, loud: false)]));
    await pumpEventQueue();
    expect(model.calls, hasLength(1));
    stream(61, tone(1));
    // The running tail was stopped, so the next part does not wait for it.
    expect(model.aborted, isTrue);
    model.gate!.complete();
    final result = await pipeline.finish(61, tone(0.2, loud: false));
    expect(result['text'], 'Frase inteira.');
    expect(model.calls, hasLength(2));
    expect(model.calls[1].samples, greaterThan(model.calls[0].samples));
  });

  test('a silent end after speech is not transcribed', () async {
    model = FakeModel(['Só isso.']);
    pipeline.begin(3);
    stream(3, Float32List.fromList([...tone(7), ...tone(1, loud: false)]));
    final result = await pipeline.finish(3, tone(3, loud: false));
    expect(result['text'], 'Só isso.');
    expect(model.calls, hasLength(1));
  });

  test('silence before speech is not transcribed', () async {
    model = FakeModel(['Agora sim.']);
    pipeline.begin(8);
    stream(8, Float32List.fromList([...tone(20, loud: false), ...tone(3)]));
    final result = await pipeline.finish(8, tone(0.2));
    expect(result['text'], 'Agora sim.');
    expect(model.calls.single.samples, lessThan(4 * sampleRate));
  });

  test('cancel drops the recording and the part in progress', () async {
    model = FakeModel(['Primeira parte.', 'De novo.'])..gate = Completer();
    pipeline.begin(4);
    stream(4, Float32List.fromList([...tone(7), ...tone(1, loud: false)]));
    await pumpEventQueue();
    pipeline.cancel();
    model.gate!.complete();
    await expectLater(
      pipeline.finish(4, tone(1)),
      throwsA(isA<PlatformException>().having((error) => error.code, 'code', 'cancelled')),
    );
    expect(history.items, isEmpty);

    // The next dictation works.
    pipeline.begin(5);
    stream(5, tone(2));
    expect((await pipeline.finish(5, tone(0.2)))['text'], 'De novo.');
  });

  final cancelled = throwsA(
    isA<PlatformException>().having((error) => error.code, 'code', 'cancelled'),
  );

  test('a decode that ends well after a cancel is still dropped', () async {
    model = _NoAbort(['Tarde demais.'])..gate = Completer();
    pipeline.begin(48);
    stream(48, tone(2));
    final finishing = pipeline.finish(48, tone(0.2));
    finishing.ignore();
    await pumpEventQueue();
    expect(model.calls, hasLength(1));
    pipeline.cancel();
    model.gate!.complete();
    await expectLater(finishing, cancelled);
    await pumpEventQueue();
    expect(history.items, isEmpty);
  });

  test('a result that the bubble does not take never reaches History', () async {
    model = FakeModel(['Primeiro.', 'Segundo.', 'Terceiro.']);
    pipeline.listen();
    Future<String> dictate(int session) async {
      pipeline.begin(session);
      stream(session, tone(2));
      return (await pipeline.finish(session, tone(0.2)))['id']! as String;
    }

    Future<Object?> deliver(String id) {
      final answer = Completer<Object?>();
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.handlePlatformMessage(
        pipelineChannel.name,
        pipelineChannel.codec.encodeMethodCall(MethodCall('delivered', {'id': id, 'ok': true})),
        (reply) => answer.complete(pipelineChannel.codec.decodeEnvelope(reply!)),
      );
      return answer.future;
    }

    // The bubble cancelled before the reply reached it. A late report changes nothing.
    final first = await dictate(41);
    pipeline.cancel();
    expect(await deliver(first), isFalse);
    expect(history.items, isEmpty);

    // The bubble took the text, so a later cancel leaves it.
    expect(await deliver(await dictate(42)), isTrue);
    pipeline.cancel();
    await pumpEventQueue();
    expect(history.items.single.text, 'Segundo.');

    // A result that was never taken is dropped when the next dictation begins.
    final third = await dictate(43);
    pipeline.begin(44);
    pipeline.cancel();
    expect(await deliver(third), isFalse);
    expect(history.items.single.text, 'Segundo.');
    final reloaded = HistoryStore(dir);
    await reloaded.load();
    expect(reloaded.items.single.text, 'Segundo.');
  });

  test('a recording keeps its Whisper model when the selection changes', () async {
    model = FakeModel(['Primeira parte.', 'segunda parte.']);
    pipeline.begin(45);
    stream(45, Float32List.fromList([...tone(7), ...tone(1, loud: false)]));
    await pumpEventQueue();
    final folder = models.dirOf(nemotron)..createSync();
    for (final file in nemotron.files) {
      File('${folder.path}/${file.name}').writeAsStringSync('model');
    }
    await settings.update(settings.settings.copyWith(model: nemotron.id));
    final result = await pipeline.finish(45, tone(3));
    expect(result['text'], 'Primeira parte. segunda parte.');
    expect(liveLoads, 0);
  });

  test('a phone that heats up while recording gets fewer threads for the next part', () async {
    model = FakeModel(['Primeira parte.', 'segunda parte.']);
    pipeline.begin(46);
    stream(46, Float32List.fromList([...tone(7), ...tone(1, loud: false)]));
    await pumpEventQueue();
    pipeline.audio(46, tone(2), thermal: 3);
    await pipeline.finish(46, tone(1));
    expect(model.calls.map((call) => call.threads), [6, 3]);
  });

  test('a Whisper model that is deleted after a switch to another is freed', () async {
    final base = modelById('ggml-base.bin')! as WhisperModel;
    await models.fileOf(base).writeAsString('model');
    var disposed = false;
    model = _DisposeSpy(['Whisper.'], () => disposed = true);
    pipeline.begin(49);
    stream(49, tone(1));
    await pipeline.finish(49, tone(0.1));
    await settings.update(settings.settings.copyWith(model: base.file));
    await models.delete(whisperModel);
    pipeline.warm();
    await pumpEventQueue();
    expect(disposed, isTrue);
  });

  test('a deleted Whisper model is freed when the bubble shows', () async {
    var disposed = false;
    model = _DisposeSpy(['Whisper.'], () => disposed = true);
    pipeline.begin(47);
    stream(47, tone(1));
    await pipeline.finish(47, tone(0.1));
    await models.delete(whisperModel);
    pipeline.warm();
    await pumpEventQueue();
    expect(disposed, isTrue);
  });

  test('Whisper is freed once the rest time after a dictation has passed', () async {
    var disposed = false;
    model = _DisposeSpy(['Primeiro.', 'Segundo.'], () => disposed = true);
    pipeline = Pipeline(
      models: models,
      settings: settings,
      dictionary: dictionary,
      history: history,
      loadModel: (_) async {
        loads++;
        return model;
      },
      countBigCores: () => 8,
      restAfter: const Duration(milliseconds: 50),
    );
    pipeline.begin(63);
    stream(63, tone(1));
    await pipeline.finish(63, tone(0.1));
    // A dictation that begins before the rest time keeps the model.
    await Future<void>.delayed(const Duration(milliseconds: 20));
    pipeline.begin(64);
    await Future<void>.delayed(const Duration(milliseconds: 80));
    expect(disposed, isFalse);
    stream(64, tone(1));
    expect((await pipeline.finish(64, tone(0.1)))['text'], 'Segundo.');
    expect(loads, 1);
    await Future<void>.delayed(const Duration(milliseconds: 80));
    expect(disposed, isTrue);
  });

  test('audio for another session is ignored', () async {
    model = FakeModel(['Certo.']);
    pipeline.begin(6);
    stream(7, tone(9));
    stream(6, tone(2));
    expect((await pipeline.finish(6, tone(0.2)))['text'], 'Certo.');
    expect(model.calls.single.samples, lessThan(3 * sampleRate));
  });

  test('a tap with no downloaded model is refused before the user speaks', () async {
    await models.fileOf(whisperModel).delete();
    expect(
      () => pipeline.begin(8),
      throwsA(isA<PlatformException>().having((error) => error.code, 'code', 'model')),
    );
    await pumpEventQueue();
    expect(loads, 0);
  });

  group('streaming', () {
    test('forwards partials with the session and returns the final text', () async {
      await useStreaming();
      await dictionary.add(DictionaryEntry('Pickforge', heard: 'Bitforge'));
      live.text = 'Olá Bitforge.';
      pipeline.begin(10);
      stream(10, tone(1));
      await pumpEventQueue();
      expect(live.calls.first, 'start 10 auto');
      live.say(10, 'Olá Bitforge');
      live.say(10, 'x' * 250);
      await pumpEventQueue();
      expect(partials, [
        {'session': 10, 'text': 'Olá Pickforge'},
        {'session': 10, 'text': 'x' * 200},
      ]);
      final result = await pipeline.finish(10, tone(0.1), app: 'chat');
      expect(result['text'], 'Olá Pickforge.');
      expect(live.calls.last, 'finish 10');
      await pipeline.delivered(result['id']! as String, true);
      expect(history.items.single.text, 'Olá Pickforge.');
      expect(history.items.single.transcript, 'Olá Bitforge.');
      expect(history.items.single.audioMs, 1100);
      expect(loads, 0);
    });

    test('one language goes to the engine as its code', () async {
      await useStreaming(languages: ['pt']);
      pipeline.begin(11);
      await pumpEventQueue();
      expect(live.calls, ['start 11 pt']);
    });

    test('audio waits until the model has loaded, and the model stays loaded', () async {
      await useStreaming();
      liveLoaded = Completer();
      pipeline.begin(12);
      pipeline.audio(12, Float32List(1600));
      pipeline.audio(12, Float32List(800));
      await pumpEventQueue();
      expect(live.calls, isEmpty);
      liveLoaded!.complete();
      await pumpEventQueue();
      expect(live.calls, ['start 12 auto', 'audio 12 1600', 'audio 12 800']);
      pipeline.audio(12, Float32List(400));
      expect(live.calls.last, 'audio 12 400');
      await pipeline.finish(12, Float32List(0));

      pipeline.begin(13);
      await pumpEventQueue();
      expect(live.calls.last, 'start 13 auto');
      expect(liveLoads, 1);
    });

    test('the model loads when the bubble shows, and the first dictation reuses it', () async {
      await useStreaming();
      pipeline.warm();
      pipeline.warm();
      await pumpEventQueue();
      expect(liveLoads, 1);
      expect(live.calls, isEmpty);
      pipeline.begin(21);
      pipeline.audio(21, Float32List(1600));
      await pumpEventQueue();
      expect(live.calls, ['start 21 auto', 'audio 21 1600']);
      expect(liveLoads, 1);
      await pipeline.finish(21, Float32List(0));
    });

    test('the streaming model is freed when the bubble shows after a switch to Whisper', () async {
      await useStreaming();
      pipeline.warm();
      await pumpEventQueue();
      await settings.update(settings.settings.copyWith(model: whisperModel.file));
      pipeline.warm();
      await pumpEventQueue();
      expect(live.disposed, isTrue);
    });

    test('suspend waits until the streaming model has left memory', () async {
      await useStreaming();
      pipeline.warm();
      await pumpEventQueue();
      live.gone = Completer();
      var ran = false;
      final done = pipeline.suspend(() async {
        ran = true;
        // The bubble shows during the work: nothing loads until the work ends.
        pipeline.warm();
        await pumpEventQueue();
        expect(liveLoads, 1);
      });
      await pumpEventQueue();
      expect(live.disposed, isTrue);
      expect(ran, isFalse);
      live.gone!.complete();
      await done;
      expect(ran, isTrue);
      await pumpEventQueue();
      expect(liveLoads, 2);
    });

    test('suspend frees Whisper too, but nothing during a dictation', () async {
      var whisperDisposed = false;
      model = _DisposeSpy(['Whisper.'], () => whisperDisposed = true);
      pipeline.begin(22);
      stream(22, tone(1));
      await pipeline.finish(22, tone(0.1));
      await pipeline.suspend(() async => expect(whisperDisposed, isTrue));

      await useStreaming();
      pipeline.begin(23);
      await pumpEventQueue();
      final suspended = pipeline.suspend(() async {});
      await pumpEventQueue();
      expect(live.disposed, isFalse);
      await pipeline.finish(23, Float32List(0));
      await suspended;
    });

    test('one suspended work runs at a time', () async {
      final first = Completer<void>();
      final order = <String>[];
      final one = pipeline.suspend(() async {
        order.add('first starts');
        await first.future;
        order.add('first ends');
      });
      final two = pipeline.suspend(() async => order.add('second starts'));
      await pumpEventQueue();
      expect(order, ['first starts']);
      first.complete();
      await Future.wait([one, two]);
      expect(order, ['first starts', 'first ends', 'second starts']);
    });

    test('a dictation during suspended work frees its model when it ends', () async {
      await useStreaming();
      final work = Completer<void>();
      final done = pipeline.suspend(() => work.future);
      await pumpEventQueue();
      pipeline.begin(26);
      await pumpEventQueue();
      expect(liveLoads, 1);
      // The work waits for the dictation and for its model to go before its next model.
      live.gone = Completer();
      var settled = false;
      pipeline.settled().then((_) => settled = true).ignore();
      await pumpEventQueue();
      expect(settled, isFalse);
      await pipeline.finish(26, Float32List(0));
      await pumpEventQueue();
      expect(live.disposed, isTrue);
      expect(settled, isFalse);
      live.gone!.complete();
      await pumpEventQueue();
      expect(settled, isTrue);
      work.complete();
      await done;
    });

    test('suspended work starts after a dictation in progress', () async {
      await useStreaming();
      pipeline.begin(31);
      await pumpEventQueue();
      var ran = false;
      final done = pipeline.suspend(() async => ran = true);
      await pumpEventQueue();
      expect(ran, isFalse);
      pipeline.cancel();
      await done;
      expect(live.disposed, isTrue);
    });

    test('a streaming model that is deleted during a dictation is freed at its end', () async {
      await useStreaming();
      pipeline.begin(27);
      await pumpEventQueue();
      await models.delete(nemotron);
      pipeline.warm();
      expect(live.disposed, isFalse);
      await pipeline.finish(27, Float32List(0));
      await pumpEventQueue();
      expect(live.disposed, isTrue);
    });

    test('each engine loads only after the other has left memory', () async {
      final order = <String>[];
      model = _DisposeSpy(['Whisper.', 'De novo.'], () => order.add('whisper freed'));
      pipeline.begin(28);
      stream(28, tone(1));
      await pipeline.finish(28, tone(0.1));

      await useStreaming();
      pipeline.begin(29);
      await pumpEventQueue();
      order.add('streaming loads: $liveLoads');
      await pipeline.finish(29, Float32List(0));
      expect(order, ['whisper freed', 'streaming loads: 1']);

      // The streaming engine takes time to leave: Whisper waits for it.
      live.gone = Completer();
      await settings.update(settings.settings.copyWith(model: whisperModel.file));
      pipeline.begin(30);
      stream(30, tone(1));
      await pumpEventQueue();
      expect(live.disposed, isTrue);
      expect(loads, 1);
      live.gone!.complete();
      expect((await pipeline.finish(30, tone(0.1)))['text'], 'De novo.');
      expect(loads, 2);
    });

    test('a warm-up that was freed while it waited loads nothing', () async {
      model = FakeModel(['Whisper.']);
      await useStreaming();
      pipeline.warm();
      await pumpEventQueue();
      expect(liveLoads, 1);
      // The engine takes time to leave, so the next warm-up waits for it.
      live.gone = Completer();
      await settings.update(settings.settings.copyWith(model: whisperModel.file));
      pipeline.warm();
      await settings.update(settings.settings.copyWith(model: nemotron.id));
      pipeline.warm();
      // A switch back to Whisper comes before the engine has gone.
      await settings.update(settings.settings.copyWith(model: whisperModel.file));
      pipeline.warm();
      live.gone!.complete();
      await pumpEventQueue();
      expect(liveLoads, 1);
      pipeline.begin(33);
      stream(33, tone(1));
      expect((await pipeline.finish(33, tone(0.1)))['text'], 'Whisper.');
    });

    test('two waits for settled at once both end', () async {
      await useStreaming();
      pipeline.warm();
      await pumpEventQueue();
      await Future.wait([pipeline.settled(), pipeline.settled()])
          .timeout(const Duration(seconds: 5));
      final work = Completer<void>();
      final done = pipeline.suspend(() => work.future);
      await Future.wait([pipeline.settled(), pipeline.settled()])
          .timeout(const Duration(seconds: 5));
      work.complete();
      await done;
    });

    test('settled waits for a dictation that began and was cancelled meanwhile', () async {
      await useStreaming();
      final work = Completer<void>();
      final done = pipeline.suspend(() => work.future);
      await pumpEventQueue();
      pipeline.begin(34);
      var settled = false;
      pipeline.settled().then((_) => settled = true).ignore();
      await pumpEventQueue();
      // A second dictation loads again, and its engine takes time to leave.
      pipeline.cancel();
      live.gone = Completer();
      pipeline.begin(35);
      pipeline.cancel();
      await pumpEventQueue();
      expect(live.disposed, isTrue);
      expect(settled, isFalse);
      live.gone!.complete();
      await pumpEventQueue();
      expect(settled, isTrue);
      work.complete();
      await done;
    });

    test('a deleted streaming model is freed when asked', () async {
      await useStreaming();
      pipeline.warm();
      await pumpEventQueue();
      await models.delete(nemotron);
      pipeline.warm();
      await pumpEventQueue();
      expect(live.disposed, isTrue);
    });

    test('a load that fails late does not free the engine of a later load', () async {
      await useStreaming();
      final first = liveLoaded = Completer();
      pipeline.begin(24);
      final finishing = pipeline.finish(24, Float32List(1600));
      finishing.ignore();
      pipeline.cancel();
      // A switch to Whisper and back asks for a second load. It waits for the first one to
      // end, so two copies are never in memory, and then it succeeds.
      await settings.update(settings.settings.copyWith(model: whisperModel.file));
      pipeline.warm();
      liveLoaded = null;
      await settings.update(settings.settings.copyWith(model: nemotron.id));
      pipeline.warm();
      await pumpEventQueue();
      expect(liveLoads, 1);
      first.completeError(const LiveException('no memory'));
      await expectLater(finishing, throwsA(isA<PlatformException>()));
      await pumpEventQueue();
      expect(liveLoads, 2);
      expect(live.disposed, isFalse);
      pipeline.begin(25);
      await pumpEventQueue();
      expect(live.calls, ['start 25 auto']);
      expect(liveLoads, 2);
    });

    test('a Whisper model is not loaded before the first tap', () async {
      pipeline.warm();
      await pumpEventQueue();
      expect(loads, 0);
      expect(liveLoads, 0);
    });

    test('cancel drops the stream and every later partial', () async {
      await useStreaming();
      live.gate = Completer();
      pipeline.begin(14);
      stream(14, tone(1));
      await pumpEventQueue();
      final finishing = pipeline.finish(14, tone(0.1));
      await pumpEventQueue();
      pipeline.cancel();
      live.say(14, 'tarde demais');
      live.gate!.complete();
      await expectLater(
        finishing,
        throwsA(isA<PlatformException>().having((error) => error.code, 'code', 'cancelled')),
      );
      expect(live.calls, contains('cancel 14'));
      expect(partials, isEmpty);
      expect(history.items, isEmpty);
    });

    test('a cancel before the model loads never starts the stream', () async {
      await useStreaming();
      liveLoaded = Completer();
      pipeline.begin(15);
      pipeline.audio(15, Float32List(1600));
      pipeline.cancel();
      liveLoaded!.complete();
      await pumpEventQueue();
      expect(live.calls, isEmpty);
      await expectLater(pipeline.finish(15, Float32List(0)), throwsA(isA<PlatformException>()));
    });

    test('partials and audio of an old session are dropped', () async {
      await useStreaming();
      pipeline.begin(16);
      await pumpEventQueue();
      pipeline.begin(17);
      await pumpEventQueue();
      pipeline.audio(16, Float32List(1600));
      live.say(16, 'velho');
      live.say(17, 'novo');
      await pumpEventQueue();
      expect(live.calls, isNot(contains('audio 16 1600')));
      expect(partials, [
        {'session': 17, 'text': 'novo'},
      ]);
      await expectLater(pipeline.finish(16, Float32List(0)), throwsA(isA<PlatformException>()));
    });

    test('switching model kind frees the other engine', () async {
      var whisperDisposed = false;
      model = _DisposeSpy(['Whisper.'], () => whisperDisposed = true);
      pipeline.begin(18);
      stream(18, tone(1));
      expect((await pipeline.finish(18, tone(0.1)))['text'], 'Whisper.');

      await useStreaming();
      pipeline.begin(19);
      await pumpEventQueue();
      expect(whisperDisposed, isTrue);
      await pipeline.finish(19, Float32List(0));

      await settings.update(settings.settings.copyWith(model: whisperModel.file));
      pipeline.begin(20);
      await pumpEventQueue();
      expect(live.disposed, isTrue);
    });
  });

  test('a silent recording does not reach Whisper', () async {
    model = FakeModel(['Obrigado.']);
    pipeline.begin(70);
    stream(70, tone(3, loud: false));
    final result = await pipeline.finish(70, tone(0.5, loud: false));
    expect(result['text'], isEmpty);
    expect(model.calls, isEmpty);
  });

  test('a short single word surrounded by silence is still transcribed', () async {
    model = FakeModel(['no']);
    pipeline.begin(72);
    stream(72, Float32List.fromList([...tone(0.3, loud: false), ...tone(0.09)]));
    final result = await pipeline.finish(72, tone(0.81, loud: false));
    expect(result['text'], 'no');
    expect(model.calls, hasLength(1));
  });

  test('intentionally repeated phrases across separate parts are kept', () async {
    model = FakeModel(['I said no.', 'I said no.']);
    pipeline.begin(73);
    stream(73, Float32List.fromList([...tone(7), ...tone(1, loud: false)]));
    await pumpEventQueue();
    final result = await pipeline.finish(73, tone(3));
    expect(result['text'], 'I said no. I said no.');
  });

  test('streaming warm-up with no dictation frees the model after restAfter', () async {
    await useStreaming();
    pipeline = Pipeline(
      models: models,
      settings: settings,
      dictionary: dictionary,
      history: history,
      loadLive: (_) async {
        liveLoads++;
        return live;
      },
      countBigCores: () => 8,
      restAfter: const Duration(milliseconds: 50),
    );
    pipeline.warm();
    await pumpEventQueue();
    expect(liveLoads, 1);
    expect(live.disposed, isFalse);
    await Future<void>.delayed(const Duration(milliseconds: 80));
    expect(live.disposed, isTrue);
  });

  test('cancelling during the first Whisper load still frees the model after restAfter', () async {
    final loadGate = Completer<Transcriber>();
    var whisperDisposed = false;
    pipeline = Pipeline(
      models: models,
      settings: settings,
      dictionary: dictionary,
      history: history,
      loadModel: (_) => loadGate.future,
      countBigCores: () => 8,
      restAfter: const Duration(milliseconds: 50),
    );
    pipeline.begin(74);
    await pumpEventQueue();
    // Cancel while the first Whisper load is still pending: `_tidy()` sees `_model == null`.
    pipeline.cancel();
    loadGate.complete(_DisposeSpy(['Ok.'], () => whisperDisposed = true));
    await pumpEventQueue();
    expect(whisperDisposed, isFalse);
    await Future<void>.delayed(const Duration(milliseconds: 80));
    await pumpEventQueue();
    expect(whisperDisposed, isTrue);
  });

  test('restNow immediately unloads idle Whisper and streaming models', () async {
    var whisperDisposed = false;
    model = _DisposeSpy(['Ok.'], () => whisperDisposed = true);
    pipeline.begin(71);
    stream(71, tone(1));
    await pipeline.finish(71, tone(0.1));
    pipeline.restNow();
    await pumpEventQueue();
    expect(whisperDisposed, isTrue);

    await useStreaming();
    pipeline.warm();
    await pumpEventQueue();
    pipeline.restNow();
    await pumpEventQueue();
    expect(live.disposed, isTrue);
  });

  test('the Whisper thread count follows big cores and heat', () {
    expect(whisperThreads(6, bigCores: 8, thermal: 0), 6);
    expect(whisperThreads(6, bigCores: 5, thermal: 0), 5);
    expect(whisperThreads(6, bigCores: 5, thermal: 2), 3);
    expect(whisperThreads(2, bigCores: 5, thermal: 4), 2);
    expect(whisperThreads(6, bigCores: 0, thermal: 1), 6);
    expect(whisperThreads(0, bigCores: 0, thermal: 0), 1);
  });

  test('a phrase Whisper repeats in a loop is kept once', () {
    const phrase = 'E aí, a gente vai testar, grava aí 20 segundos.';
    expect(dropRepeats('Último cenário. $phrase $phrase $phrase'), 'Último cenário. $phrase');
    expect(dropRepeats('vai testar agora, Vai testar agora. Pronto'), 'vai testar agora, Pronto');
    // Short repeats and words that only come back later stay.
    expect(dropRepeats('não, não, não. Sim'), 'não, não, não. Sim');
    // Whisper writes dots for a pause.
    expect(dropRepeats('Tá vendo? ... ... … Então'), 'Tá vendo? Então');
    expect(dropRepeats('... ...'), '');
    expect(dropRepeats('sei lá... fim'), 'sei lá... fim');
    expect(dropRepeats('a casa é a casa  dele'), 'a casa é a casa  dele');
    expect(dropRepeats('não, não, não, não, não, não.'), 'não, não, não, não, não, não.');
    expect(
      dropRepeats('me ajuda, me ajuda, me ajuda, me ajuda'),
      'me ajuda, me ajuda, me ajuda, me ajuda',
    );
    expect(
      dropRepeats('A temperatura é -5. A temperatura é 5.'),
      'A temperatura é -5. A temperatura é 5.',
    );
    expect(dropRepeats('A dose é .5. A dose é 5.'), 'A dose é .5. A dose é 5.');
    expect(dropRepeats('Vai ou vai. Vai ou vai.'), 'Vai ou vai.');
    expect(dropRepeats('...Vai testar agora. Vai testar agora.'), '...Vai testar agora.');
  });
}

/// A decode that is past its last abort check: it ends well after a cancel.
class _NoAbort extends FakeModel {
  _NoAbort(super.texts);

  @override
  void abort() {}
}

class _DisposeSpy extends FakeModel {
  _DisposeSpy(super.texts, this.onDispose);

  final void Function() onDispose;

  @override
  Future<void> dispose() async => onDispose();
}
