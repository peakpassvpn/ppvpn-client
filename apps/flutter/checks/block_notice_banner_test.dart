import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ppvpn_flutter/block_notice_banner.dart';
import 'package:ppvpn_flutter/main.dart';
import 'package:ppvpn_flutter/phone/phone.dart';
import 'package:ppvpn_flutter/sample.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/shell.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;

rust.UiBlockNotice _sampleNotice({String? helpUrl}) => rust.UiBlockNotice(
  domain: 'example.com',
  atRfc3339: '2026-12-29T06:00:00Z',
  titleZhCn: '已拦截策略限制域名',
  titleZhHant: '已攔截策略限制網域',
  titleEn: 'Domain blocked by policy',
  messageZhCn: '该域名已被当前配置文件拦截。',
  messageZhHant: '該網域已被目前設定檔攔截。',
  messageEn: 'This domain was blocked by the active profile.',
  helpUrl: helpUrl,
);

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  const pushChannel = MethodChannel('com.peakpassvpn.ppvpn/push');

  tearDown(() {
    Settings.language.value = rust.UiLanguage.system;
    binding.defaultBinaryMessenger.setMockMethodCallHandler(pushChannel, null);
  });

  test('resolveBlockNoticeCopy selects zh-CN, zh-Hant, and en with fallback', () {
    final notice = _sampleNotice();

    final zhCn = resolveBlockNoticeCopy(
      notice,
      setting: rust.UiLanguage.chinese,
      systemLocale: const Locale('en', 'US'),
    );
    expect(zhCn.title, '已拦截策略限制域名');
    expect(zhCn.message, '该域名已被当前配置文件拦截。');

    final zhHantTw = resolveBlockNoticeCopy(
      notice,
      setting: rust.UiLanguage.system,
      systemLocale: const Locale('zh', 'TW'),
    );
    expect(zhHantTw.title, '已攔截策略限制網域');
    expect(zhHantTw.learnMoreLabel, '了解詳情');

    final zhHantScript = resolveBlockNoticeCopy(
      notice,
      setting: rust.UiLanguage.system,
      systemLocale: const Locale.fromSubtags(languageCode: 'zh', scriptCode: 'Hant'),
    );
    expect(zhHantScript.title, '已攔截策略限制網域');

    final en = resolveBlockNoticeCopy(
      notice,
      setting: rust.UiLanguage.english,
      systemLocale: const Locale('zh', 'CN'),
    );
    expect(en.title, 'Domain blocked by policy');
    expect(en.learnMoreLabel, 'Learn more');

    final enFallbackOnly = const rust.UiBlockNotice(
      domain: 'fallback.example',
      atRfc3339: '2026-12-29T06:00:00Z',
      titleZhCn: '',
      titleZhHant: '',
      titleEn: 'English only title',
      messageZhCn: '',
      messageZhHant: '',
      messageEn: 'English only message',
    );
    final fallback = resolveBlockNoticeCopy(
      enFallbackOnly,
      setting: rust.UiLanguage.chinese,
      systemLocale: const Locale('zh', 'CN'),
    );
    expect(fallback.title, 'English only title');
    expect(fallback.message, 'English only message');
  });

  test('postDesktopBlockNotice posts OS local notifications on macOS and Windows', () async {
    Settings.language.value = rust.UiLanguage.chinese;
    final macCalls = <MethodCall>[];
    binding.defaultBinaryMessenger.setMockMethodCallHandler(pushChannel, (call) async {
      macCalls.add(call);
      return null;
    });

    await postDesktopBlockNotice(
      _sampleNotice(),
      channel: pushChannel,
      isWindowsOverride: false,
      isMacOSOverride: true,
    );
    expect(macCalls.length, 1);
    expect(macCalls.single.method, 'showLocalNotice');
    expect(macCalls.single.arguments, {
      'domain': 'example.com',
      'title': '已拦截策略限制域名',
      'body': '该域名已被当前配置文件拦截。',
    });

    Settings.language.value = rust.UiLanguage.english;
    final winCalls = <(String, String, String)>[];
    await postDesktopBlockNotice(
      _sampleNotice(),
      isWindowsOverride: true,
      isMacOSOverride: false,
      windowsToast: ({required domain, required title, required body}) {
        winCalls.add((domain, title, body));
      },
    );
    expect(winCalls, [
      (
        'example.com',
        'Domain blocked by policy',
        'This domain was blocked by the active profile.',
      ),
    ]);

    // Empty title + message never posts an empty OS notification.
    macCalls.clear();
    await postDesktopBlockNotice(
      const rust.UiBlockNotice(
        domain: 'empty.example',
        atRfc3339: '2026-12-29T06:00:00Z',
        titleZhCn: ' ',
        titleZhHant: '',
        titleEn: '',
        messageZhCn: '',
        messageZhHant: '',
        messageEn: '',
      ),
      channel: pushChannel,
      isWindowsOverride: false,
      isMacOSOverride: true,
    );
    expect(macCalls, isEmpty);
  });

  testWidgets('desktop Shell and mobile PhoneShell never render a persistent Overview block banner', (
    tester,
  ) async {
    Settings.language.value = rust.UiLanguage.chinese;
    final app = sampleState();
    app.blockNotice.value = _sampleNotice(
      helpUrl: 'https://www.example.test/guides/domain-policy',
    );

    tester.view.physicalSize = const Size(980, 680);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.reset);

    await tester.pumpWidget(PrototypeApp(notice: Shell(app: app)));
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.byKey(const ValueKey('block-notice-banner')), findsNothing);
    expect(find.text('已拦截策略限制域名'), findsNothing);

    tester.view.physicalSize = const Size(390, 844);
    await tester.pumpWidget(PrototypeApp(notice: PhoneShell(app: app)));
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.byKey(const ValueKey('block-notice-banner')), findsNothing);
    expect(find.text('已拦截策略限制域名'), findsNothing);

    tester.view.physicalSize = const Size(900, 1100);
    await tester.pumpWidget(PrototypeApp(notice: PhoneShell(app: app)));
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.byKey(const ValueKey('block-notice-banner')), findsNothing);
    expect(find.text('已拦截策略限制域名'), findsNothing);

    await tester.pumpWidget(const SizedBox());
  });
}
