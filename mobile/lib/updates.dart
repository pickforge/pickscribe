import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:crypto/crypto.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import 'bridge.dart';

/// Whether this build looks for new versions on GitHub and installs them. A store build sets
/// `--dart-define=LALIA_UPDATES=false` (or legacy `PICKSCRIBE_UPDATES=false`). It must also
/// drop REQUEST_INSTALL_PACKAGES and the install receiver from AndroidManifest.xml.
const updatesEnabled =
    bool.fromEnvironment('LALIA_UPDATES', defaultValue: true) &&
    bool.fromEnvironment('PICKSCRIBE_UPDATES', defaultValue: true);

/// The primary release asset that this app installs, with a legacy fallback during transition.
const apkAsset = 'lalia-android-arm64-v8a.apk';
const legacyApkAsset = 'pickscribe-android-arm64-v8a.apk';

const _releases = 'https://github.com/pickforge/pickscribe/releases';

/// A MAJOR.MINOR.PATCH version, as in the app's version name and in update.json.
@immutable
class Version implements Comparable<Version> {
  const Version(this.major, this.minor, this.patch);

  final int major;
  final int minor;
  final int patch;

  static final _pattern = RegExp(r'^(\d{1,4})\.(\d{1,4})\.(\d{1,4})$');

  /// Null unless [text] is exactly three numbers, so a prerelease name never matches.
  static Version? parse(String text) {
    final match = _pattern.firstMatch(text);
    if (match == null) return null;
    return Version(int.parse(match[1]!), int.parse(match[2]!), int.parse(match[3]!));
  }

  @override
  int compareTo(Version other) {
    if (major != other.major) return major.compareTo(other.major);
    if (minor != other.minor) return minor.compareTo(other.minor);
    return patch.compareTo(other.patch);
  }

  bool operator >(Version other) => compareTo(other) > 0;

  @override
  bool operator ==(Object other) => other is Version && compareTo(other) == 0;

  @override
  int get hashCode => Object.hash(major, minor, patch);

  @override
  String toString() => '$major.$minor.$patch';
}

/// The Android APK of one release, with the size and SHA-256 that update.json lists for it.
@immutable
class Release {
  const Release(this.version, this.size, this.sha256, {this.assetName = apkAsset});

  final Version version;
  final int size;
  final String sha256;
  final String assetName;
}

final _sha256 = RegExp(r'^[0-9a-fA-F]{64}$');

/// Reads update.json and ignores fields it does not know. Accepts [apkAsset] first and falls
/// back to [legacyApkAsset] during the rename transition. Throws a [FormatException] when it
/// has no valid version or no valid Android asset entry.
Release parseManifest(String text) {
  if (jsonDecode(text) case {
    'version': final String name,
    'assets': final Map<String, Object?> assets,
  }) {
    final version = Version.parse(name);
    if (version != null) {
      for (final assetName in const [apkAsset, legacyApkAsset]) {
        if (assets[assetName] case {'size': final int size, 'sha256': final String hash}) {
          if (size > 0 && size <= 1 << 30 && _sha256.hasMatch(hash)) {
            return Release(version, size, hash.toLowerCase(), assetName: assetName);
          }
        }
      }
    }
  }
  throw const FormatException('update.json has no valid Android release');
}

/// The Kotlin side of updates. Its handlers live with the screen, so only call it while the
/// screen is open.
class UpdateBridge {
  const UpdateBridge();

  static const _channel = MethodChannel('pickscribe/updates');

  /// The installed version name, such as 0.3.0.
  Future<String> version() async => (await const SystemBridge().status()).version;

  /// Whether the user allowed PickScribe to install apps.
  Future<bool> canInstall() async => await _channel.invokeMethod<bool>('canInstall') ?? false;

  /// Opens the system page where the user allows PickScribe to install apps.
  Future<void> openInstallSettings() => _channel.invokeMethod<void>('openInstallSettings');

  /// Hands the APK at [path] to the system installer. The result arrives through [onEnded].
  Future<void> install(String path) => _channel.invokeMethod<void>('install', {'path': path});

  /// Calls [handler] with the PackageInstaller status when an install fails or the user
  /// cancels it. A successful install restarts the app instead.
  void onEnded(void Function(int status) handler) {
    _channel.setMethodCallHandler((call) async {
      if (call.method == 'installEnded') handler(call.arguments as int);
    });
  }
}

enum UpdateStage { none, available, downloading, installing, failed }

/// Looks for a newer release when the screen opens, and installs it when the user asks. The
/// request carries nothing from the user: no text, audio, history, or dictionary. Nothing
/// here runs from the bubble or the dictation pipeline.
class Updater extends ChangeNotifier {
  Updater({
    required Directory cache,
    this.bridge = const UpdateBridge(),
    this.every = const Duration(hours: 6),
    @visibleForTesting this.releases = _releases,
  }) : dir = Directory('${cache.path}/updates') {
    bridge.onEnded(_ended);
  }

  final UpdateBridge bridge;

  /// The shortest time between two checks.
  final Duration every;
  final String releases;

  /// Where the APK waits for the installer, in the app's private cache.
  final Directory dir;

  UpdateStage stage = UpdateStage.none;

  /// The newer release, or null when the app is up to date.
  Release? release;

  /// From 0 to 1 while downloading.
  double progress = 0;
  String? error;

  DateTime? _checkedAt;
  bool _askedToAllow = false;
  HttpClient? _client;

  // Counts update runs, so a cancelled run never changes the stage of the next one.
  int _runs = 0;

  // Names each download's partial file, so a cancelled download never deletes the next one.
  int _downloads = 0;

  // The latest download. A retry waits until a cancelled one has stopped, so two downloads
  // never touch the folder at once.
  Future<File>? _downloading;

  bool get _busy => stage == UpdateStage.downloading || stage == UpdateStage.installing;

  /// Runs when the screen comes to the foreground: continues an update that waited for the
  /// install permission, and checks for a new version when the last check is old enough.
  Future<void> resumed() async {
    try {
      if (_askedToAllow) {
        _askedToAllow = false;
        if (await bridge.canInstall()) return await update();
      }
      await check();
    } on Exception catch (error) {
      // Such as when the screen closed before the call reached it.
      debugPrint('Update resume failed: ${error.runtimeType}');
    }
  }

  /// Reads update.json and offers its release only when it is newer than the installed app.
  Future<void> check() async {
    final now = DateTime.now();
    if (_busy || (_checkedAt != null && now.difference(_checkedAt!) < every)) return;
    _checkedAt = now;
    final Release latest;
    final Version? installed;
    try {
      latest = parseManifest(await _fetchText(Uri.parse('$releases/latest/download/update.json')));
      installed = Version.parse(await bridge.version());
    } on Object catch (error) {
      // A failed check shows nothing. The next one runs after [every].
      debugPrint('Update check failed: ${error.runtimeType}');
      return;
    }
    if (_busy) return;
    if (installed != null && latest.version > installed) {
      if (release?.version != latest.version) {
        release = latest;
        stage = UpdateStage.available;
        error = null;
      }
    } else {
      release = null;
      stage = UpdateStage.none;
      await _clear();
    }
    notifyListeners();
  }

  Future<String> _fetchText(Uri url) async {
    final client = HttpClient()..connectionTimeout = const Duration(seconds: 20);
    try {
      final response = await (await client.getUrl(url)).close().timeout(_stall);
      if (response.statusCode != HttpStatus.ok) {
        throw HttpException('HTTP ${response.statusCode}', uri: url);
      }
      final bytes = BytesBuilder(copy: false);
      await for (final chunk in response.timeout(_stall)) {
        bytes.add(chunk);
        if (bytes.length > 64 * 1024) throw const FormatException('update.json is too large');
      }
      return utf8.decode(bytes.takeBytes());
    } finally {
      client.close(force: true);
    }
  }

  Future<bool> canInstall() => bridge.canInstall();

  /// Sends the user to allow installs. The update continues when the screen comes back.
  Future<void> allowInstalls() async {
    _askedToAllow = true;
    await bridge.openInstallSettings();
  }

  /// Downloads the release, checks it, and opens the system installer. The caller first makes
  /// sure that [canInstall] is true. While the installer waits, this opens it again.
  Future<void> update() async {
    final release = this.release;
    if (release == null || stage == UpdateStage.downloading) return;
    final run = ++_runs;
    stage = UpdateStage.downloading;
    progress = 0;
    error = null;
    notifyListeners();
    try {
      final previous = _downloading;
      final current = _downloading = () async {
        if (previous != null) await previous.then((_) {}, onError: (_) {});
        return download(release, run: run, (value) {
          if (run == _runs && value - progress >= 0.01) {
            progress = value;
            notifyListeners();
          }
        });
      }();
      final apk = await current;
      if (run != _runs) return;
      stage = UpdateStage.installing;
      notifyListeners();
      await bridge.install(apk.path);
    } on Object catch (error) {
      if (run != _runs) return;
      stage = UpdateStage.failed;
      this.error = _describe(error);
      notifyListeners();
    }
  }

  /// Stops a download in progress.
  void cancel() {
    if (stage != UpdateStage.downloading) return;
    _runs++;
    stage = UpdateStage.available;
    _client?.close(force: true);
    notifyListeners();
  }

  /// Writes the APK of [release] to the cache and returns it once its size and SHA-256 match
  /// update.json. A file that fails the check, or a partial one, is deleted and never handed
  /// to the installer. An APK that a cancelled install left behind is used again if it
  /// still passes the check.
  @visibleForTesting
  Future<File> download(
    Release release,
    void Function(double progress) onProgress, {
    int? run,
  }) async {
    // A cancel or a newer run bumps [_runs]. This run then stops at its next step, even when
    // the cancel came before its HTTP client existed.
    run ??= _runs;
    void stopIfCancelled() {
      if (run != _runs) throw const _Cancelled();
    }

    await dir.create(recursive: true);
    stopIfCancelled();
    final apk = File('${dir.path}/lalia-${release.version}.apk');
    if (await apk.exists()) {
      if (await apk.length() == release.size && await _hashOf(apk) == release.sha256) return apk;
    }
    stopIfCancelled();
    await _clear();
    await dir.create(recursive: true);
    stopIfCancelled();
    final part = File('${apk.path}.${++_downloads}.part');
    final client = _client = HttpClient()..connectionTimeout = const Duration(seconds: 20);
    try {
      final url = Uri.parse('$releases/download/v${release.version}/${release.assetName}');
      final response = await (await client.getUrl(url)).close().timeout(_stall);
      if (response.statusCode != HttpStatus.ok) {
        throw HttpException('HTTP ${response.statusCode}', uri: url);
      }
      final sink = part.openWrite();
      final digest = _DigestSink();
      final hasher = sha256.startChunkedConversion(digest);
      var received = 0;
      try {
        await for (final chunk in response.timeout(_stall)) {
          received += chunk.length;
          if (received > release.size) throw const _SizeMismatch();
          sink.add(chunk);
          hasher.add(chunk);
          onProgress(received / release.size);
        }
      } finally {
        await sink.close();
      }
      hasher.close();
      if (received != release.size) throw const _SizeMismatch();
      if (digest.value.toString() != release.sha256) {
        throw const FileSystemException('The download failed its SHA-256 check');
      }
      await part.rename(apk.path);
      return apk;
    } catch (_) {
      if (await part.exists()) await part.delete();
      rethrow;
    } finally {
      if (identical(_client, client)) _client = null;
      client.close(force: true);
    }
  }

  void _ended(int status) {
    if (stage != UpdateStage.installing) return;
    if (status == _statusAborted) {
      // The user said no. The checked APK stays for the next tap.
      stage = UpdateStage.available;
    } else {
      stage = UpdateStage.failed;
      error = switch (status) {
        _statusConflict => 'It conflicts with the installed app.',
        _statusStorage => 'There is not enough storage.',
        _statusIncompatible => 'This phone cannot install it.',
        _ => 'Android did not install it.',
      };
      unawaited(_clear());
    }
    notifyListeners();
  }

  Future<void> _clear() async {
    try {
      if (await dir.exists()) await dir.delete(recursive: true);
    } on FileSystemException {
      // The next download writes over what is left.
    }
  }

  static const _stall = Duration(seconds: 30);

  // PackageInstaller statuses.
  static const _statusAborted = 3;
  static const _statusConflict = 5;
  static const _statusStorage = 6;
  static const _statusIncompatible = 7;

  static Future<String> _hashOf(File file) async {
    final digest = _DigestSink();
    final hasher = sha256.startChunkedConversion(digest);
    await file.openRead().forEach(hasher.add);
    hasher.close();
    return digest.value.toString();
  }

  static String _describe(Object error) => switch (error) {
    SocketException() || TimeoutException() => 'No connection. Try again.',
    TlsException() => 'Could not make a secure connection to GitHub.',
    HttpException(:final message) => 'GitHub answered $message.',
    _SizeMismatch() => 'The download has the wrong size.',
    FileSystemException(:final message) => '$message.',
    PlatformException(:final message) => message ?? 'Android did not install it.',
    _ => 'The update failed.',
  };
}

class _SizeMismatch implements Exception {
  const _SizeMismatch();
}

class _Cancelled implements Exception {
  const _Cancelled();
}

class _DigestSink implements Sink<Digest> {
  late Digest value;

  @override
  void add(Digest data) => value = data;

  @override
  void close() {}
}
