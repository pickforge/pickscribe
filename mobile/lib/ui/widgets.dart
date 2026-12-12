import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:flutter/scheduler.dart';

import '../services.dart';
import 'calliope_bust.dart';
import 'theme.dart';

/// The big left-aligned title at the top of each tab.
class PageHeader extends StatelessWidget {
  const PageHeader(this.title, {super.key, this.actions = const []});

  final String title;
  final List<Widget> actions;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(18, 12, 8, 8),
      child: Row(
        children: [
          Expanded(child: Text(title, style: Theme.of(context).textTheme.headlineMedium)),
          ...actions,
        ],
      ),
    );
  }
}

/// A titled group of rows on one card, using spacing instead of dividers.
class Section extends StatelessWidget {
  const Section({super.key, this.title, required this.children, this.padding});

  final String? title;
  final List<Widget> children;
  final EdgeInsetsGeometry? padding;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: padding ?? const EdgeInsets.fromLTRB(18, 0, 18, 20),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          if (title != null)
            Padding(
              padding: const EdgeInsets.fromLTRB(4, 0, 4, 8),
              child: Text(title!.toUpperCase(), style: Theme.of(context).textTheme.labelSmall),
            ),
          SurfaceCard(
            child: Padding(
              padding: const EdgeInsets.symmetric(vertical: 4),
              child: Column(
                children: [
                  for (var i = 0; i < children.length; i++) ...[
                    if (i > 0) const SizedBox(height: 2),
                    children[i],
                  ],
                ],
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class SurfaceCard extends StatelessWidget {
  const SurfaceCard({super.key, required this.child, this.color = Palette.surface});

  final Widget child;
  final Color color;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: color,
      clipBehavior: Clip.antiAlias,
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(22)),
      child: child,
    );
  }
}

/// A settings row with an optional value on the right and a chevron when it opens a page.
class SettingRow extends StatelessWidget {
  const SettingRow({
    super.key,
    required this.title,
    this.icon,
    this.value,
    this.trailing,
    this.onTap,
  });

  final String title;
  final IconData? icon;
  final String? value;
  final Widget? trailing;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    return ListTile(
      minTileHeight: 56,
      leading: icon == null ? null : Icon(icon, size: 22),
      title: Text(title),
      onTap: onTap,
      trailing:
          trailing ??
          Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              if (value != null)
                ConstrainedBox(
                  // Large text leaves the title more room, so it never breaks inside a word.
                  constraints: BoxConstraints(
                    maxWidth:
                        MediaQuery.sizeOf(context).width *
                        (MediaQuery.textScalerOf(context).scale(1) > 1.5 ? 0.26 : 0.42),
                  ),
                  child: Text(
                    value!,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(color: Palette.muted, fontSize: 14),
                  ),
                ),
              if (onTap != null) ...[
                const SizedBox(width: 4),
                const Icon(Icons.chevron_right_rounded, color: Palette.muted),
              ],
            ],
          ),
    );
  }
}

/// A short centered message with Calliope sleeping, for empty lists.
class EmptyState extends StatelessWidget {
  const EmptyState(this.message, {super.key, this.action});

  final String message;
  final Widget? action;

  @override
  Widget build(BuildContext context) {
    return Center(
      child: Padding(
        padding: const EdgeInsets.all(40),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const CalliopeBust(
              state: CalliopeState.sleeping,
              width: 110,
              height: 132,
              animate: false,
            ),
            const SizedBox(height: 12),
            const Text(
              'sleeping',
              style: TextStyle(fontFamily: mono, fontSize: 11, color: Palette.muted),
            ),
            const SizedBox(height: 10),
            Text(
              message,
              textAlign: TextAlign.center,
              style: const TextStyle(color: Palette.muted, fontSize: 15, height: 1.45),
            ),
            if (action != null) ...[const SizedBox(height: 20), action!],
          ],
        ),
      ),
    );
  }
}

/// Canonical Pickforge v3 Tablet mark: marble writing tablet with lower-right chip and ember.
/// Solid below 64 px; 1-bit Bayer 4x4 dithered at 8 fps at 64 px and above (static when faded
/// or when reduced motion is enabled).
class BrandMark extends StatefulWidget {
  const BrandMark({super.key, this.size = 48, this.faded = false});

  final double size;
  final bool faded;

  @override
  State<BrandMark> createState() => _BrandMarkState();
}

class _BrandMarkState extends State<BrandMark> with SingleTickerProviderStateMixin {
  Ticker? _ticker;
  int _step = 0;

  bool get _shouldAnimate {
    if (widget.size < 64 || widget.faded) return false;
    return !MediaQuery.disableAnimationsOf(context);
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    _syncTicker();
  }

  @override
  void didUpdateWidget(BrandMark oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.size != widget.size || oldWidget.faded != widget.faded) {
      _syncTicker();
    }
  }

  void _syncTicker() {
    if (_shouldAnimate) {
      _ticker ??= createTicker((elapsed) {
        final next = elapsed.inMilliseconds ~/ 125;
        if (next != _step) setState(() => _step = next);
      });
      if (!_ticker!.isActive) _ticker!.start();
    } else {
      _ticker?.stop();
    }
  }

  @override
  void dispose() {
    _ticker?.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final dither = widget.size >= 64;
    final reducedMotion = widget.faded || MediaQuery.disableAnimationsOf(context);
    return CustomPaint(
      size: Size.square(widget.size),
      painter: dither
          ? _DitherTabletPainter(faded: widget.faded, reducedMotion: reducedMotion, t: _step / 8.0)
          : _SolidTabletPainter(faded: widget.faded),
    );
  }
}

/// Draws the solid 48x48 Tablet mark (used under 64 px and inside the bubble).
void _paintSolidTablet(Canvas canvas, double size, {required Color marble, Color? ember}) {
  canvas.save();
  canvas.scale(size / 48);
  final tablet = Path()
    ..addRRect(
      RRect.fromRectAndRadius(const Rect.fromLTWH(8, 4, 29, 37), const Radius.circular(6)),
    );
  final chip = Path()..addOval(Rect.fromCircle(center: const Offset(35, 38), radius: 10.2));
  final carved = Path.combine(PathOperation.difference, tablet, chip);
  canvas.drawPath(carved, Paint()..color = marble);
  if (ember != null) {
    canvas.drawCircle(const Offset(35.5, 38.5), 6.3, Paint()..color = ember);
  }
  canvas.restore();
}

class _SolidTabletPainter extends CustomPainter {
  const _SolidTabletPainter({required this.faded});

  final bool faded;

  @override
  void paint(Canvas canvas, Size size) {
    _paintSolidTablet(
      canvas,
      size.shortestSide,
      marble: faded ? Palette.muted : Palette.marble,
      ember: faded ? null : Palette.ember,
    );
  }

  @override
  bool shouldRepaint(_SolidTabletPainter oldDelegate) => faded != oldDelegate.faded;
}

class _DitherTabletPainter extends CustomPainter {
  const _DitherTabletPainter({required this.faded, required this.reducedMotion, required this.t});

  final bool faded;
  final bool reducedMotion;
  final double t;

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

  static bool _insideTablet(double x, double y) {
    final dx = math.max((x - 22.5).abs() - 14.5 + 6.0, 0.0);
    final dy = math.max((y - 22.5).abs() - 18.5 + 6.0, 0.0);
    return math.sqrt(dx * dx + dy * dy) <= 6.0;
  }

  @override
  void paint(Canvas canvas, Size size) {
    const n = 36;
    const k = n / 48.0;
    final cell = size.shortestSide / n;
    final az = ((225 + (reducedMotion ? 0 : 14 * math.sin(t * 0.7))) * math.pi) / 180;
    final lx = math.cos(az);
    final ly = math.sin(az);
    final glow = faded ? 0.0 : (reducedMotion ? 0.8 : 0.72 + 0.28 * math.sin(t * 2.2));
    final marblePaint = Paint()..color = faded ? Palette.muted : Palette.marble;
    final emberPaint = Paint()..color = Palette.ember;

    for (var y = 0; y < n; y++) {
      for (var x = 0; x < n; x++) {
        final px = (x + 0.5) / k;
        final py = (y + 0.5) / k;
        final thr = _bayer[(x & 3) + ((y & 3) << 2)];
        final bd = math.sqrt((px - 35) * (px - 35) + (py - 38) * (py - 38));
        final ed = math.sqrt((px - 35.5) * (px - 35.5) + (py - 38.5) * (py - 38.5));

        Paint? paint;
        if (ed <= 6.3) {
          if (!faded) paint = emberPaint;
        } else if (bd > 10.2 && _insideTablet(px, py)) {
          final edge =
              !_insideTablet(px - 1.4, py - 1.4) ||
              !_insideTablet(px + 1.4, py - 1.4) ||
              !_insideTablet(px - 1.4, py + 1.4);
          final lit = 0.6 + (0.52 * ((px - 22.5) * lx + (py - 22.5) * ly)) / 18;
          final heat = glow > 0 ? math.max(0.0, 1.0 - (bd - 10.2) / (8 + 5 * glow)) * glow : 0.0;
          if (lit > thr || (edge && lit > 0.3)) {
            paint = marblePaint;
          } else if (heat > thr * 1.05) {
            paint = emberPaint;
          }
        }
        if (paint != null) {
          canvas.drawRect(Rect.fromLTWH(x * cell, y * cell, cell + 0.25, cell + 0.25), paint);
        }
      }
    }
  }

  @override
  bool shouldRepaint(_DitherTabletPainter oldDelegate) =>
      faded != oldDelegate.faded ||
      reducedMotion != oldDelegate.reducedMotion ||
      t != oldDelegate.t;
}

/// The bubble as it looks over other apps at rest, for the size and opacity preview. It
/// matches BubbleView.kt.
class BubbleGlyph extends StatelessWidget {
  const BubbleGlyph({super.key, required this.size, this.opacity = 1});

  final double size;
  final double opacity;

  @override
  Widget build(BuildContext context) => Opacity(
    opacity: opacity,
    child: CustomPaint(size: Size.square(size), painter: const _BubblePainter()),
  );
}

class _BubblePainter extends CustomPainter {
  const _BubblePainter();

  @override
  void paint(Canvas canvas, Size size) {
    final s = size.shortestSide;
    final center = size.center(Offset.zero);
    final radius = s / 2 - s * 0.06;
    canvas.drawCircle(center, radius, Paint()..color = Palette.surface);
    canvas.drawCircle(
      center,
      radius,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = s * 0.03
        ..color = Palette.border,
    );
    final markSize = radius * 1.15;
    canvas.save();
    canvas.translate(center.dx - markSize / 2, center.dy - markSize / 2);
    _paintSolidTablet(canvas, markSize, marble: Palette.marble, ember: Palette.ember);
    canvas.restore();
  }

  @override
  bool shouldRepaint(_BubblePainter oldDelegate) => false;
}

/// Another app's icon, or a neutral placeholder while it loads or when the app is gone.
class AppIcon extends StatelessWidget {
  const AppIcon(this.package, {super.key, this.size = 20});

  final String package;
  final double size;

  @override
  Widget build(BuildContext context) {
    final system = ServicesScope.of(context).system;
    return ListenableBuilder(
      listenable: system,
      builder: (context, _) {
        final icon = system.app(package)?.icon;
        if (icon != null) {
          return Image.memory(icon, width: size, height: size, gaplessPlayback: true);
        }
        return Container(
          width: size,
          height: size,
          decoration: BoxDecoration(
            color: Palette.raised,
            borderRadius: BorderRadius.circular(size / 4),
          ),
        );
      },
    );
  }
}

/// A rating from 1 to 5 as a row of short bars.
class Meter extends StatelessWidget {
  const Meter({super.key, required this.label, required this.value});

  final String label;
  final int value;

  @override
  Widget build(BuildContext context) {
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Text(label, style: const TextStyle(fontSize: 12, color: Palette.muted)),
        const SizedBox(width: 6),
        for (var i = 1; i <= 5; i++)
          Container(
            width: 10,
            height: 4,
            margin: const EdgeInsets.only(right: 2),
            decoration: BoxDecoration(
              color: i <= value ? Palette.marble : Palette.raised,
              borderRadius: BorderRadius.circular(2),
            ),
          ),
      ],
    );
  }
}

/// A small rounded pill label, such as "Not inserted" on a history item.
class Tag extends StatelessWidget {
  const Tag(this.text, {super.key, this.color = Palette.ember});

  final String text;
  final Color color;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 3),
      decoration: BoxDecoration(
        color: color.withValues(alpha: 0.14),
        borderRadius: BorderRadius.circular(999),
      ),
      child: Text(
        text,
        style: TextStyle(fontFamily: mono, fontSize: 11, fontWeight: FontWeight.w500, color: color),
      ),
    );
  }
}
