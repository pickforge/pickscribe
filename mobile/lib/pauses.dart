import 'dart:math';
import 'dart:typed_data';

/// Tracks how loud a recording is, 30 ms at a time, to find the pauses where a long dictation
/// can be cut into parts that are transcribed while the user keeps speaking. It follows
/// `src/pauses.rs` on the desktop, with longer parts, since the phone transcribes slower.
class SpeechLevels {
  static const frame = 480;

  /// A part is at least this long before a pause may end it, since Whisper encodes at least
  /// 7 seconds anyway and short parts lose context.
  static const minPart = 6 * 16000;

  /// A part with no pause is cut at its quietest moment after this long.
  static const maxPart = 20 * 16000;

  // A pause of at least 500 ms ends a part.
  static const _pauseFrames = 17;

  // This much quiet after speech makes the tail worth transcribing ahead of time.
  static const _settledFrames = 10;

  // The quiet kept around trimmed speech.
  static const _padding = 6400;

  // A recording with nothing louder than this is silence, even with no contrast in it.
  static const _silence = -50.0;

  // The last two seconds, where a pause shows even after long speech with none.
  static const _recentFrames = 66;

  final _levels = <double>[];

  // The same levels in rising order, for the quiet and the loud level of the recording.
  final _sorted = <double>[];

  // Scratch buffer reused on each frame so `_push` does not allocate a new list 33 times/s.
  final _recent = <double>[];

  // The quiet level of the last two seconds.
  double _recentQuiet = 0;

  // The loudest that two seconds of the recording have been. Long quiet after speech does
  // not lower it, so the threshold stays.
  double _loudest = double.negativeInfinity;

  // The frames that end 500 ms of quiet, each with the frame to cut at. Each frame is judged
  // when it comes, so a pause is found no matter how late the audio is read.
  final _pauses = <(int, int)>[];

  /// Measures the complete frames of [audio] that are not measured yet.
  void add(Float32List audio, int length) {
    for (var start = _levels.length * frame; start + frame <= length; start += frame) {
      _push(_level(audio, start, start + frame));
    }
  }

  /// Measures the end of a finished recording too, which may not fill a frame.
  void addRest(Float32List audio, int length) {
    add(audio, length);
    final start = _levels.length * frame;
    if (start < length) _push(_level(audio, start, length));
  }

  /// The samples measured so far.
  int get measured => _levels.length * frame;

  void _push(double level) {
    var at = 0;
    var high = _sorted.length;
    while (at < high) {
      final middle = (at + high) ~/ 2;
      if (_sorted[middle] < level) {
        at = middle + 1;
      } else {
        high = middle;
      }
    }
    _sorted.insert(at, level);
    _levels.add(level);
    final length = _levels.length;
    final from = max(0, length - _recentFrames);
    _recent.clear();
    for (var i = from; i < length; i++) {
      _recent.add(_levels[i]);
    }
    _recent.sort();
    _recentQuiet = _recent[_recent.length ~/ 10];
    if (_recent.length >= 33) _loudest = max(_loudest, _recent[_recent.length * 9 ~/ 10]);
    final threshold = this.threshold;
    if (length >= _pauseFrames && threshold != null) {
      final quiet = _levels.skip(length - _pauseFrames).every((level) => level < threshold);
      if (quiet) _pauses.add((length - 1, _boundary(length - 1)));
    }
  }

  // The frame to cut at in the pause that ends at frame [end]: its middle, or the nearest
  // place with quiet on both sides, so the cut splits no soft sound.
  int _boundary(int end) {
    final middle = end + 1 - _pauseFrames ~/ 2;
    final floor = _floor;
    if (floor == null) return middle;
    int? best;
    for (var cut = end + 2 - _pauseFrames; cut <= end; cut++) {
      if (_levels[cut - 1] >= floor || _levels[cut] >= floor) continue;
      if (best == null || (cut - middle).abs() < (best - middle).abs()) best = cut;
    }
    return best ?? middle;
  }

  /// The loudness between silence and speech in this recording, in dB, or null when the two
  /// are too close to tell apart, as in loud noise or a recording with no pause. A quiet
  /// recording with no contrast is all silence so far.
  double? get threshold => _aboveQuiet(12);

  /// Whether a silence floor has been established for this recording.
  bool get hasFloor => _floor != null;

  // The loudness below which audio is left out of what Whisper hears. It is lower than
  // [threshold], so a soft last phrase is kept even over a noisy room: a cut in the wrong
  // place costs little, but trimmed speech is lost text.
  double? get _floor => _aboveQuiet(6);

  double? _aboveQuiet(double margin) {
    final length = _levels.length;
    if (length < 33) return null;
    // Speech that is a small share of the recording still sets the loud level, and a pause
    // after long speech with none still sets the quiet one.
    final loud = max(_sorted[length * 9 ~/ 10], _loudest);
    final quiet = min(_sorted[length ~/ 10], _recentQuiet);
    if (loud - quiet < 15) return loud < _silence ? _silence : null;
    return min(quiet + margin, loud - 10);
  }

  /// Where to end the part that starts at sample [start], or null to keep listening. A part
  /// ends in the middle of the first long pause after [minPart], or at its quietest moment
  /// once it reaches [maxPart]. No part is longer than [maxPart], even when much more audio
  /// waits.
  int? cut(int start) {
    final first = start ~/ frame;
    final length = _levels.length;
    if ((length - first) * frame < minPart) return null;
    final limit = min(length, first + maxPart ~/ frame);
    // A pause counts when all of it comes after the shortest part.
    final earliest = first + minPart ~/ frame + _pauseFrames - 1;
    var low = 0;
    var high = _pauses.length;
    while (low < high) {
      final middle = (low + high) ~/ 2;
      if (_pauses[middle].$1 < earliest) {
        low = middle + 1;
      } else {
        high = middle;
      }
    }
    if (low < _pauses.length && _pauses[low].$1 < limit) return _pauses[low].$2 * frame;
    if ((length - first) * frame < maxPart) return null;
    return _quietest(first + minPart ~/ frame, limit) * frame;
  }

  /// The speech in samples [start] to [end], with a little quiet kept around it, or null when
  /// that span is silent. Without a clear threshold, the whole span counts as speech.
  (int, int)? speech(int start, int end) {
    final floor = _floor;
    if (floor == null) return (start, end);
    final last = min((end + frame - 1) ~/ frame, _levels.length);
    int? from;
    int? to;
    for (var i = start ~/ frame; i < last; i++) {
      if (_levels[i] < floor) continue;
      from ??= i;
      to = i + 1;
    }
    if (from == null || to == null) return null;
    return (max(start, from * frame - _padding), min(end, to * frame + _padding));
  }

  /// How many of samples [start] to [end] are speech, soft sounds too, without the quiet
  /// between words. Without a clear threshold, all of them count.
  int spoken(int start, int end) {
    final floor = _floor;
    if (floor == null) return max(0, end - start);
    final last = min((end + frame - 1) ~/ frame, _levels.length);
    var samples = 0;
    for (var i = start ~/ frame; i < last; i++) {
      if (_levels[i] >= floor) samples += min((i + 1) * frame, end) - max(i * frame, start);
    }
    return samples;
  }

  /// Whether speech came after sample [since] and at least 300 ms of quiet follows it now.
  bool settled(int since) {
    final threshold = this.threshold;
    final quietFrom = _levels.length - _settledFrames;
    if (threshold == null || quietFrom < 0) return false;
    if (_levels.skip(quietFrom).any((level) => level >= threshold)) return false;
    for (var i = since ~/ frame; i < quietFrom; i++) {
      if (_levels[i] >= threshold) return true;
    }
    return false;
  }

  // The middle of the quietest 300 ms between frames [from] and [to].
  int _quietest(int from, int to) {
    const window = 10;
    var best = from;
    var bestSum = double.infinity;
    var sum = 0.0;
    for (var i = from; i < to; i++) {
      sum += _levels[i];
      if (i - from >= window) sum -= _levels[i - window];
      if (i - from >= window - 1 && sum < bestSum) {
        bestSum = sum;
        best = i + 1 - window;
      }
    }
    return best + window ~/ 2;
  }
}

double _level(Float32List audio, int start, int end) {
  var sum = 0.0;
  for (var i = start; i < end; i++) {
    sum += audio[i] * audio[i];
  }
  return 10 * log(sum / (end - start) + 1e-10) / ln10;
}
