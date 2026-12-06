import 'package:flutter_test/flutter_test.dart';
import 'package:pickscribe/live.dart';

void main() {
  test('collapses runs of whitespace and trims', () {
    expect(cleanLiveText(' Olá.  Tudo bem?\n Sim. '), 'Olá. Tudo bem? Sim.');
    expect(cleanLiveText('   '), '');
  });

  test('one language is passed on, several are detected', () {
    expect(liveLanguage(['pt']), 'pt');
    expect(liveLanguage(['pt', 'en']), 'auto');
  });
}
