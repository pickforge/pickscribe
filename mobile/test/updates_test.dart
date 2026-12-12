import 'dart:convert';
import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:pickforge_lalia/updates.dart';

class FakeBridge extends UpdateBridge {
  FakeBridge(this.installed);

  final String installed;

  @override
  Future<String> version() async => installed;

  @override
  void onEnded(void Function(int status) handler) {}
}

void main() {
  test('versions compare by number, and a prerelease name is not a version', () {
    final current = Version.parse('0.3.0')!;
    expect(Version.parse('0.3.1')! > current, isTrue);
    expect(Version.parse('1.0.0')! > Version.parse('0.99.99')!, isTrue);
    expect(Version.parse('0.10.0')! > Version.parse('0.9.0')!, isTrue);
    expect(Version.parse('0.3.0')! > current, isFalse);
    expect(Version.parse('0.2.9')! > current, isFalse);
    for (final bad in ['v0.3.1', '0.3', '0.3.1-rc.1', '0.3.1+4', ' 0.3.1', '']) {
      expect(Version.parse(bad), isNull, reason: bad);
    }
  });

  test('update.json gives the APK and ignores the rest', () {
    final release = parseManifest(
      jsonEncode({
        'version': '0.3.1',
        'notes': 'ignored',
        'assets': {
          'lalia-x86_64-unknown-linux-gnu.tar.xz': {'size': 9, 'sha256': '0' * 64},
          apkAsset: {'size': 456, 'sha256': 'AB' * 32, 'extra': true},
        },
      }),
    );
    expect(release.version, const Version(0, 3, 1));
    expect(release.size, 456);
    expect(release.sha256, 'ab' * 32);
    expect(release.assetName, apkAsset);

    final fallback = parseManifest(
      jsonEncode({
        'version': '0.3.2',
        'assets': {
          legacyApkAsset: {'size': 789, 'sha256': 'CD' * 32},
        },
      }),
    );
    expect(fallback.version, const Version(0, 3, 2));
    expect(fallback.assetName, legacyApkAsset);

    for (final bad in [
      {'version': '0.3.1', 'assets': <String, Object>{}},
      {
        'version': 'v0.3.1',
        'assets': {
          apkAsset: {'size': 1, 'sha256': '0' * 64},
        },
      },
      {
        'version': '0.3.1',
        'assets': {
          apkAsset: {'size': 1, 'sha256': 'xyz'},
        },
      },
      {
        'version': '0.3.1',
        'assets': {
          apkAsset: {'size': 0, 'sha256': '0' * 64},
        },
      },
    ]) {
      expect(() => parseManifest(jsonEncode(bad)), throwsFormatException);
    }
  });

  group('against a release server', () {
    late HttpServer server;
    late Directory cache;
    final apk = utf8.encode('a new Lalia');
    var manifest = '';

    setUp(() async {
      cache = await Directory.systemTemp.createTemp('updates');
      server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
      server.listen((request) {
        final path = request.uri.path;
        if (path.endsWith('/latest/download/update.json')) {
          request.response.write(manifest);
        } else if (path.endsWith('/$apkAsset')) {
          request.response.add(apk);
        } else {
          request.response.statusCode = HttpStatus.notFound;
        }
        request.response.close();
      });
    });
    tearDown(() async {
      await server.close(force: true);
      await cache.delete(recursive: true);
    });

    Updater updater(String installed) => Updater(
      cache: cache,
      bridge: FakeBridge(installed),
      releases: 'http://127.0.0.1:${server.port}/releases',
    );

    String manifestFor(String version) => jsonEncode({
      'version': version,
      'assets': {
        apkAsset: {'size': apk.length, 'sha256': '${sha256.convert(apk)}'},
      },
    });

    test('offers only a newer version, never the same or an older one', () async {
      for (final (latest, offered) in [('0.3.1', true), ('0.3.0', false), ('0.2.9', false)]) {
        manifest = manifestFor(latest);
        final check = updater('0.3.0');
        await check.check();
        expect(check.release != null, offered, reason: latest);
        expect(check.stage, offered ? UpdateStage.available : UpdateStage.none);
      }
    });

    test('a download that fails its size or SHA-256 check is deleted', () async {
      final updates = updater('0.3.0');
      for (final release in [
        Release(const Version(0, 3, 1), apk.length + 1, '${sha256.convert(apk)}'),
        Release(const Version(0, 3, 1), apk.length - 1, '${sha256.convert(apk)}'),
        Release(const Version(0, 3, 1), apk.length, '0' * 64),
      ]) {
        await expectLater(updates.download(release, (_) {}), throwsA(anything));
        expect(updates.dir.listSync(), isEmpty);
      }

      final good = Release(const Version(0, 3, 1), apk.length, '${sha256.convert(apk)}');
      final file = await updates.download(good, (_) {});
      expect(file.readAsBytesSync(), apk);
      expect(updates.dir.listSync().map((entry) => entry.path), [file.path]);
    });
  });
}
