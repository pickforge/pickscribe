import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:pickforge_lalia/live.dart';

void main() {
  test('collapses runs of whitespace and trims', () {
    expect(cleanLiveText(' Olá.  Tudo bem?\n Sim. '), 'Olá. Tudo bem? Sim.');
    expect(cleanLiveText('   '), '');
  });

  test('one language is passed on, several are detected', () {
    expect(liveLanguage(['pt']), 'pt');
    expect(liveLanguage(['pt', 'en']), 'auto');
  });

  group('the worker', () {
    late List<Object> replies;
    late List<_FakeStream> streams;
    late bool closed;
    late void Function(Object? message) worker;
    final pcm = Float32List(1600);

    setUp(() {
      replies = [];
      streams = [];
      closed = false;
      worker = liveWorker(
        replies.add,
        open: (language) {
          streams.add(_FakeStream(language));
          return streams.last;
        },
        close: () => closed = true,
      );
    });

    test('sends the text when it changes, and the whole text at finish', () {
      worker(('start', 1, 'pt'));
      streams.single.texts = [null, 'Olá', 'Olá', 'Olá mundo'];
      for (var i = 0; i < 4; i++) {
        worker(('audio', 1, pcm));
      }
      worker(('finish', 1));
      expect(streams.single.language, 'pt');
      expect(replies, [
        ('partial', 1, 'Olá'),
        ('partial', 1, 'Olá mundo'),
        ('final', 1, 'the end'),
      ]);
      expect(streams.single.freed, isTrue);
    });

    test('ignores the audio of another dictation', () {
      worker(('start', 2, 'auto'));
      streams.single.texts = ['new'];
      worker(('audio', 1, pcm));
      expect(replies, isEmpty);
      expect(streams.single.added, 0);
    });

    test('a new dictation frees the one before it', () {
      worker(('start', 1, 'pt'));
      worker(('start', 2, 'pt'));
      expect(streams.first.freed, isTrue);
      worker(('finish', 1));
      worker(('finish', 2));
      expect(replies, [('cancelled', 1), ('final', 2, 'the end')]);
    });

    test('a finish after a cancel is cancelled', () {
      worker(('start', 1, 'pt'));
      worker(('cancel', 1));
      worker(('finish', 1));
      expect(streams.single.freed, isTrue);
      expect(replies, [('cancelled', 1)]);
    });

    test('a failure while the user speaks reaches the finish that follows', () {
      worker(('start', 1, 'pt'));
      streams.single.fails = true;
      worker(('audio', 1, pcm));
      worker(('audio', 1, pcm));
      worker(('finish', 1));
      expect(streams.single.freed, isTrue);
      expect(replies, [
        ('error', 1, 'Transcription failed: Bad state: broken'),
        ('error', 1, 'Transcription failed: Bad state: broken'),
      ]);
    });

    test('a stream that cannot start fails the finish that follows', () {
      worker = liveWorker(replies.add, open: (_) => throw StateError('broken'), close: () {});
      worker(('start', 1, 'pt'));
      worker(('audio', 1, pcm));
      worker(('finish', 1));
      expect(replies, [
        ('error', 1, 'Transcription failed: Bad state: broken'),
        ('error', 1, 'Transcription failed: Bad state: broken'),
      ]);
    });

    test('a failure at finish is reported once', () {
      worker(('start', 1, 'pt'));
      streams.single.fails = true;
      worker(('finish', 1));
      expect(replies, [('error', 1, 'Transcription failed: Bad state: broken')]);
    });

    test('dispose frees the stream and the recognizer', () {
      worker(('start', 1, 'pt'));
      worker(('dispose',));
      expect(streams.single.freed, isTrue);
      expect(closed, isTrue);
    });
  });
}

class _FakeStream implements LiveStream {
  _FakeStream(this.language);

  final String language;
  List<String?> texts = [];
  bool fails = false;
  bool freed = false;
  int added = 0;

  @override
  String? add(Float32List pcm) {
    if (fails) throw StateError('broken');
    return added < texts.length ? texts[added++] : null;
  }

  @override
  String end() {
    if (fails) throw StateError('broken');
    return 'the end';
  }

  @override
  void free() => freed = true;
}
