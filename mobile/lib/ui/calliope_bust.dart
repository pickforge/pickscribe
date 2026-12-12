import 'dart:async';
import 'dart:math' as math;
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/scheduler.dart';
import 'package:flutter/services.dart';

import 'theme.dart';

/// Behavioral states of the Calliope presence bust.
enum CalliopeState {
  idle('idle'),
  thinking('thinking'),
  writing('writing'),
  needsYou('needs you'),
  error('error'),
  sleeping('sleeping');

  const CalliopeState(this.label);

  /// Calm lowercase Geist Mono state label shown beneath Calliope.
  final String label;

  /// Only `needs you` turns ember; all other states use muted ink.
  Color get labelColor => this == CalliopeState.needsYou ? Palette.ember : Palette.muted;
}

/// Original 1-bit Bayer 4x4 dithered Calliope marble bust with live states and forge light.
/// Steps its bitmap at 8 fps while respecting reduced motion; idle and sleeping carry no ember.
class CalliopeBust extends StatefulWidget {
  const CalliopeBust({
    super.key,
    required this.state,
    this.width = 110,
    this.height = 132,
    this.animate = true,
  });

  final CalliopeState state;
  final double width;
  final double height;
  final bool animate;

  @override
  State<CalliopeBust> createState() => _CalliopeBustState();
}

class _CalliopeBustState extends State<CalliopeBust> with SingleTickerProviderStateMixin {
  static const _srcW = 220;
  static const _srcH = 264;
  static const _eyeMidX = (127.0 + 157.0) / 2.0;
  static const _eyeMidY = (97.0 + 97.0) / 2.0;
  static const _talkPattern = <int>[1, 0, 1, 1, 0, 1, 0, 0];

  static const _bayer = <double>[
    0.5 / 16,
    8.5 / 16,
    2.5 / 16,
    10.5 / 16,
    12.5 / 16,
    4.5 / 16,
    14.5 / 16,
    6.5 / 16,
    3.5 / 16,
    11.5 / 16,
    1.5 / 16,
    9.5 / 16,
    15.5 / 16,
    7.5 / 16,
    13.5 / 16,
    5.5 / 16,
  ];

  static const _poseAssets = <String, String>{
    'base': 'assets/busts/bust-caliope.jpg',
    'thinking': 'assets/busts/bust-caliope-pensando.jpg',
    'speaking': 'assets/busts/bust-caliope-falando.jpg',
    'waiting': 'assets/busts/bust-caliope-esperando.jpg',
    'sleeping': 'assets/busts/bust-caliope-dormindo.jpg',
  };

  static final Map<String, Float32List> _lumCache = {};

  Ticker? _ticker;
  int _step = 0;
  ui.Image? _frame;
  bool _rendering = false;
  bool _dirty = false;
  bool _disposed = false;

  int get _bufW => widget.width >= 200 ? (widget.width / 2).round() : widget.width.round();
  int get _bufH => widget.height >= 200 ? (widget.height / 2).round() : widget.height.round();

  bool get _shouldAnimate {
    if (!widget.animate) return false;
    return !MediaQuery.disableAnimationsOf(context);
  }

  String _poseKeyForStep(int step) {
    return switch (widget.state) {
      CalliopeState.idle => 'base',
      CalliopeState.thinking || CalliopeState.error => 'thinking',
      CalliopeState.writing => _talkPattern[(step >> 1) % 8] == 1 ? 'speaking' : 'base',
      CalliopeState.needsYou => 'waiting',
      CalliopeState.sleeping => 'sleeping',
    };
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    _syncTicker();
    _requestFrame();
  }

  @override
  void didUpdateWidget(CalliopeBust oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.state != widget.state ||
        oldWidget.width != widget.width ||
        oldWidget.height != widget.height ||
        oldWidget.animate != widget.animate) {
      _syncTicker();
      _requestFrame();
    }
  }

  void _syncTicker() {
    if (_shouldAnimate) {
      _ticker ??= createTicker((elapsed) {
        final next = elapsed.inMilliseconds ~/ 125;
        if (next != _step) {
          _step = next;
          _requestFrame();
        }
      });
      if (!_ticker!.isActive) _ticker!.start();
    } else {
      _ticker?.stop();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    _ticker?.dispose();
    _frame?.dispose();
    super.dispose();
  }

  Future<Float32List?> _loadLuminance(String poseKey, int w, int h) async {
    final key = '$poseKey:$w:$h';
    final cached = _lumCache[key];
    if (cached != null) return cached;

    final asset = _poseAssets[poseKey];
    if (asset == null) return null;
    try {
      final data = await rootBundle.load(asset);
      final codec = await ui.instantiateImageCodec(data.buffer.asUint8List());
      final frame = await codec.getNextFrame();
      final srcImage = frame.image;
      final raw = await srcImage.toByteData(format: ui.ImageByteFormat.rawRgba);
      final imgW = srcImage.width;
      final imgH = srcImage.height;
      srcImage.dispose();
      codec.dispose();
      if (raw == null) return null;

      final bytes = raw.buffer.asUint8List();
      final square = w == h;
      double sx0 = 0;
      double sy0 = 0;
      double sw = imgW.toDouble();
      double sh = imgH.toDouble();
      if (square) {
        final crop = 188.0 * (imgW / _srcW);
        sx0 = (_eyeMidX * (imgW / _srcW) - crop * 0.5).clamp(0.0, imgW - crop);
        sy0 = (_eyeMidY * (imgH / _srcH) - crop * 0.46).clamp(0.0, imgH - crop);
        sw = crop;
        sh = crop;
      }

      final lum = Float32List(w * h);
      for (var y = 0; y < h; y++) {
        final sy = (sy0 + ((y + 0.5) / h) * sh).floor().clamp(0, imgH - 1);
        for (var x = 0; x < w; x++) {
          final sx = (sx0 + ((x + 0.5) / w) * sw).floor().clamp(0, imgW - 1);
          lum[y * w + x] = bytes[(sy * imgW + sx) * 4] / 255.0;
        }
      }
      _lumCache[key] = lum;
      return lum;
    } on Object {
      return null;
    }
  }

  void _requestFrame() {
    if (_rendering) {
      _dirty = true;
      return;
    }
    _renderNow();
  }

  Future<void> _renderNow() async {
    _rendering = true;
    try {
      final w = _bufW.clamp(16, 220);
      final h = _bufH.clamp(16, 264);
      final poseKey = _poseKeyForStep(_step);
      final lum = await _loadLuminance(poseKey, w, h);
      if (_disposed || lum == null) return;

      final reduced = !_shouldAnimate;
      final t = _step / 8.0;
      final (az, gain, ember) = _stateLight(widget.state, t, reduced);
      final rgba = _dither(lum, w, h, az: az, gain: gain, ember: ember, square: w == h);

      final completer = Completer<ui.Image>();
      ui.decodeImageFromPixels(rgba, w, h, ui.PixelFormat.rgba8888, completer.complete);
      final nextImage = await completer.future;
      if (_disposed) {
        nextImage.dispose();
        return;
      }
      final prev = _frame;
      setState(() => _frame = nextImage);
      prev?.dispose();
    } finally {
      _rendering = false;
      if (_dirty && !_disposed) {
        _dirty = false;
        _requestFrame();
      }
    }
  }

  static (double az, double gain, double ember) _stateLight(
    CalliopeState state,
    double t,
    bool reduced,
  ) {
    final s = reduced ? 0.0 : 1.0;
    return switch (state) {
      CalliopeState.idle => (225 + 22 * math.sin(0.7 * t) * s, 1.08, 0.0),
      CalliopeState.thinking => (
        225 + 55 * math.sin(1.1 * t) * s,
        1.02,
        0.42 + 0.10 * math.sin(2 * t) * s,
      ),
      CalliopeState.writing => (225 + 10 * math.sin(2 * t) * s, 1.10, 0.55),
      CalliopeState.needsYou => (250.0, 1.12, 0.82 + 0.18 * math.sin(2.6 * t) * s),
      CalliopeState.error => (225.0, 0.60, 0.0),
      CalliopeState.sleeping => (225.0, 0.62 + 0.06 * math.sin(0.9 * t) * s, 0.0),
    };
  }

  static Uint8List _dither(
    Float32List lum,
    int w,
    int h, {
    required double az,
    required double gain,
    required double ember,
    required bool square,
  }) {
    final rad = az * math.pi / 180.0;
    final lx = math.cos(rad);
    final ly = math.sin(rad);
    final dd = math.max(2, ((2 + 5 * ember) * (w / 110.0)).round());
    final out = Uint8List(w * h * 4);

    for (var y = 0; y < h; y++) {
      final ny = y / h;
      for (var x = 0; x < w; x++) {
        final i = y * w + x;
        final l = lum[i];
        if (l <= 0.075) continue;

        final thr = _bayer[(x & 3) + ((y & 3) << 2)];
        final nx = x / w;
        var v = l * (1 + 0.75 * ((nx - 0.5) * -lx + (ny - 0.45) * -ly)) * gain;
        v = ((v - 0.06) * 1.12).clamp(0.0, 1.0);
        if (square) {
          v *= math.min(1.0, math.min((1 - ny) / 0.34, math.min(nx / 0.10, (1 - nx) / 0.10)));
        } else if (ny > 0.82) {
          v *= ((1 - ny) / 0.18).clamp(0.0, 1.0);
        }

        var alpha = v > thr ? 255 : 0;
        var r = 233;
        var g = 230;
        var b = 223;

        if (ember > 0.02) {
          var e = 0.0;
          for (var n = 1; n <= dd; n++) {
            final xx = x + n;
            final yy = y + (n >> 1);
            if (xx >= w || yy >= h || lum[yy * w + xx] <= 0.075) {
              e = (1 - (n - 1) / dd) * math.min(1.0, ember * 1.6);
              break;
            }
          }
          if (ember > 0.5) {
            e = math.max(e, (1 - v) * 0.5 * ember * math.min(1.0, ny + 0.2));
          }
          if (square) {
            e *= math.min(1.0, (1 - ny) / 0.34);
          } else if (ny > 0.82) {
            e *= ((1 - ny) / 0.18).clamp(0.0, 1.0);
          }
          if (e > 0.72 || (alpha == 0 && e > thr)) {
            alpha = 255;
            r = 255;
            g = 122;
            b = 26;
          }
        }

        if (alpha > 0) {
          final p = i * 4;
          out[p] = r;
          out[p + 1] = g;
          out[p + 2] = b;
          out[p + 3] = alpha;
        }
      }
    }
    return out;
  }

  @override
  Widget build(BuildContext context) {
    return SizedBox(
      width: widget.width,
      height: widget.height,
      child: _frame == null
          ? const SizedBox.shrink()
          : RawImage(
              image: _frame,
              width: widget.width,
              height: widget.height,
              fit: BoxFit.contain,
              filterQuality: FilterQuality.none,
            ),
    );
  }
}
