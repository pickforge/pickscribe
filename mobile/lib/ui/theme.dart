import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

/// Pickforge Studio v3 ("Marble and Ember" — Pontilhado) dark palette, written by hand.
abstract final class Palette {
  static const canvas = Color(0xFF0A0A0B);
  static const surface = Color(0xFF0F0F11);
  static const raised = Color(0xFF17171A);
  static const border = Color(0x1AFFFFFF);
  static const text = Color(0xFFF2F2F3);
  static const muted = Color(0xFF8B8B93);
  static const faint = Color(0xFF8B8B93);
  static const marble = Color(0xFFE9E6DF);
  static const onMarble = Color(0xFF0A0A0B);
  static const ember = Color(0xFFFF7A1A);
  static const emberDark = Color(0xFFC2410C);
  static const emberWash = Color(0x24FF7A1A);
  static const danger = Color(0xFFFF6B6B);
}

const display = 'GFS Didot';
const sans = 'Geist';
const mono = 'GeistMono';

const _scheme = ColorScheme.dark(
  primary: Palette.marble,
  onPrimary: Palette.onMarble,
  primaryContainer: Palette.raised,
  onPrimaryContainer: Palette.text,
  secondary: Palette.ember,
  onSecondary: Palette.canvas,
  surface: Palette.canvas,
  onSurface: Palette.text,
  onSurfaceVariant: Palette.muted,
  surfaceContainerLowest: Palette.canvas,
  surfaceContainerLow: Palette.surface,
  surfaceContainer: Palette.surface,
  surfaceContainerHigh: Palette.raised,
  surfaceContainerHighest: Palette.raised,
  outline: Palette.muted,
  outlineVariant: Palette.border,
  error: Palette.danger,
  onError: Palette.canvas,
);

const _text = TextTheme(
  headlineMedium: TextStyle(
    fontFamily: display,
    fontSize: 28,
    fontWeight: FontWeight.w400,
    letterSpacing: -0.34,
    height: 1.08,
    color: Palette.text,
  ),
  headlineSmall: TextStyle(
    fontFamily: display,
    fontSize: 24,
    fontWeight: FontWeight.w400,
    letterSpacing: -0.28,
    height: 1.1,
    color: Palette.text,
  ),
  titleLarge: TextStyle(
    fontFamily: display,
    fontSize: 21,
    fontWeight: FontWeight.w400,
    letterSpacing: -0.2,
    height: 1.12,
    color: Palette.text,
  ),
  titleMedium: TextStyle(
    fontSize: 16,
    fontWeight: FontWeight.w500,
    letterSpacing: -0.1,
    color: Palette.text,
  ),
  titleSmall: TextStyle(fontSize: 14, fontWeight: FontWeight.w500, color: Palette.text),
  bodyLarge: TextStyle(fontSize: 15, height: 1.5, color: Palette.text),
  bodyMedium: TextStyle(fontSize: 14, height: 1.45, color: Palette.text),
  bodySmall: TextStyle(fontSize: 13, height: 1.35, color: Palette.muted),
  labelLarge: TextStyle(fontSize: 14, fontWeight: FontWeight.w500, color: Palette.text),
  labelMedium: TextStyle(fontSize: 12, fontWeight: FontWeight.w500, color: Palette.text),
  // Mono uppercase section and day headers (10 sp, 0.12em tracking).
  labelSmall: TextStyle(
    fontFamily: mono,
    fontSize: 10,
    fontWeight: FontWeight.w500,
    letterSpacing: 1.2,
    color: Palette.muted,
  ),
);

const _listTile = ListTileThemeData(
  contentPadding: EdgeInsets.symmetric(horizontal: 18),
  iconColor: Palette.muted,
  titleTextStyle: TextStyle(
    fontFamily: sans,
    fontSize: 15,
    fontWeight: FontWeight.w500,
    color: Palette.text,
  ),
  subtitleTextStyle: TextStyle(fontFamily: sans, fontSize: 13, color: Palette.muted),
  leadingAndTrailingTextStyle: TextStyle(fontFamily: sans, fontSize: 14, color: Palette.muted),
);

const _pill = StadiumBorder();

ThemeData buildTheme() {
  return ThemeData(
    useMaterial3: true,
    brightness: Brightness.dark,
    colorScheme: _scheme,
    fontFamily: sans,
    textTheme: _text,
    scaffoldBackgroundColor: Palette.canvas,
    splashFactory: InkSparkle.splashFactory,
    appBarTheme: const AppBarTheme(
      backgroundColor: Palette.canvas,
      surfaceTintColor: Colors.transparent,
      scrolledUnderElevation: 0,
      centerTitle: false,
      titleTextStyle: TextStyle(
        fontFamily: display,
        fontSize: 22,
        fontWeight: FontWeight.w400,
        letterSpacing: -0.25,
        color: Palette.text,
      ),
      systemOverlayStyle: SystemUiOverlayStyle(
        statusBarColor: Colors.transparent,
        statusBarIconBrightness: Brightness.light,
        systemNavigationBarColor: Palette.canvas,
      ),
    ),
    navigationBarTheme: _navigationBar(),
    filledButtonTheme: FilledButtonThemeData(
      style: FilledButton.styleFrom(
        backgroundColor: Palette.marble,
        foregroundColor: Palette.onMarble,
        disabledBackgroundColor: Palette.raised,
        disabledForegroundColor: Palette.muted,
        minimumSize: const Size(0, 48),
        padding: const EdgeInsets.symmetric(horizontal: 22),
        shape: _pill,
        textStyle: const TextStyle(fontFamily: sans, fontSize: 14.5, fontWeight: FontWeight.w600),
      ),
    ),
    outlinedButtonTheme: OutlinedButtonThemeData(
      style: OutlinedButton.styleFrom(
        backgroundColor: Palette.raised,
        foregroundColor: Palette.text,
        minimumSize: const Size(0, 48),
        padding: const EdgeInsets.symmetric(horizontal: 22),
        side: const BorderSide(color: Palette.border),
        shape: _pill,
        textStyle: const TextStyle(fontFamily: sans, fontSize: 14.5, fontWeight: FontWeight.w500),
      ),
    ),
    textButtonTheme: TextButtonThemeData(
      style: TextButton.styleFrom(
        foregroundColor: Palette.marble,
        shape: _pill,
        textStyle: const TextStyle(fontFamily: sans, fontSize: 14, fontWeight: FontWeight.w600),
      ),
    ),
    sliderTheme: SliderThemeData(
      activeTrackColor: Palette.marble,
      inactiveTrackColor: Palette.raised,
      thumbColor: Palette.marble,
      overlayColor: Palette.border,
      trackHeight: 4,
      tickMarkShape: SliderTickMarkShape.noTickMark,
    ),
    switchTheme: _switch(),
    inputDecorationTheme: _input(),
    bottomSheetTheme: const BottomSheetThemeData(
      backgroundColor: Palette.surface,
      surfaceTintColor: Colors.transparent,
      showDragHandle: true,
      dragHandleColor: Palette.muted,
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.vertical(top: Radius.circular(22))),
    ),
    dialogTheme: DialogThemeData(
      backgroundColor: Palette.surface,
      surfaceTintColor: Colors.transparent,
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(22)),
    ),
    snackBarTheme: SnackBarThemeData(
      behavior: SnackBarBehavior.floating,
      backgroundColor: Palette.raised,
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(20)),
      contentTextStyle: const TextStyle(fontFamily: sans, color: Palette.text, fontSize: 14),
      actionTextColor: Palette.ember,
    ),
    listTileTheme: _listTile,
    floatingActionButtonTheme: _floatingButton(),
    dividerTheme: const DividerThemeData(color: Palette.border, thickness: 1, space: 1),
    progressIndicatorTheme: const ProgressIndicatorThemeData(
      color: Palette.ember,
      linearTrackColor: Palette.raised,
    ),
    chipTheme: ChipThemeData(
      backgroundColor: Palette.raised,
      selectedColor: Palette.marble,
      side: BorderSide.none,
      labelStyle: TextStyle(
        fontFamily: sans,
        fontSize: 13.5,
        fontWeight: FontWeight.w500,
        color: WidgetStateColor.resolveWith(
          (states) => states.contains(WidgetState.selected) ? Palette.onMarble : Palette.text,
        ),
      ),
      shape: _pill,
      checkmarkColor: Palette.onMarble,
    ),
  );
}

NavigationBarThemeData _navigationBar() => NavigationBarThemeData(
  backgroundColor: Palette.canvas,
  surfaceTintColor: Colors.transparent,
  indicatorColor: Palette.raised,
  indicatorShape: _pill,
  height: 68,
  labelTextStyle: WidgetStateProperty.resolveWith(
    (states) => TextStyle(
      fontFamily: sans,
      fontSize: 12,
      fontWeight: FontWeight.w500,
      color: states.contains(WidgetState.selected) ? Palette.text : Palette.muted,
    ),
  ),
  iconTheme: WidgetStateProperty.resolveWith(
    (states) => IconThemeData(
      size: 22,
      color: states.contains(WidgetState.selected) ? Palette.marble : Palette.muted,
    ),
  ),
);

SwitchThemeData _switch() => SwitchThemeData(
  thumbColor: WidgetStateProperty.resolveWith(
    (states) => states.contains(WidgetState.selected) ? Palette.onMarble : Palette.muted,
  ),
  trackColor: WidgetStateProperty.resolveWith(
    (states) => states.contains(WidgetState.selected) ? Palette.marble : Palette.raised,
  ),
  trackOutlineColor: const WidgetStatePropertyAll(Colors.transparent),
);

InputDecorationTheme _input() => InputDecorationTheme(
  filled: true,
  fillColor: Palette.raised,
  contentPadding: const EdgeInsets.symmetric(horizontal: 18, vertical: 14),
  border: OutlineInputBorder(borderRadius: BorderRadius.circular(20), borderSide: BorderSide.none),
  focusedBorder: OutlineInputBorder(
    borderRadius: BorderRadius.circular(20),
    borderSide: const BorderSide(color: Palette.marble, width: 1.5),
  ),
  errorBorder: OutlineInputBorder(
    borderRadius: BorderRadius.circular(20),
    borderSide: const BorderSide(color: Palette.danger),
  ),
  labelStyle: const TextStyle(color: Palette.muted),
  floatingLabelStyle: const TextStyle(color: Palette.marble),
  hintStyle: const TextStyle(color: Palette.muted),
);

FloatingActionButtonThemeData _floatingButton() => const FloatingActionButtonThemeData(
  backgroundColor: Palette.marble,
  foregroundColor: Palette.onMarble,
  elevation: 0,
  focusElevation: 0,
  hoverElevation: 0,
  highlightElevation: 0,
  extendedTextStyle: TextStyle(fontFamily: sans, fontSize: 14.5, fontWeight: FontWeight.w600),
  shape: _pill,
);
