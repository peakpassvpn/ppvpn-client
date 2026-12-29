import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ppvpn_flutter/app_state.dart';
import 'package:ppvpn_flutter/block_notice_banner.dart';
import 'package:ppvpn_flutter/main.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;

rust.UiSnapshot _connectedSnapshot({
  rust.UiPhase phase = rust.UiPhase.connected,
  String? teamId = 'team-1',
}) => rust.UiSnapshot(
  auth: rust.UiAuth.signedIn,
  teamId: teamId,
  profile: rust.UiProfile.ready,
  profilePrevious: false,
  phase: phase,
  standardReady: true,
  unread: 0,
  routingMode: rust.UiRoutingMode.rules,
  serviceInstalled: true,
  connectionMode: rust.UiConnectionMode.compatible,
  canTakeOver: false,
  suggestCompatible: false,
  apiUnreachable: false,
);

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
  TestWidgetsFlutterBinding.ensureInitialized();

  tearDown(() {
    Settings.language.value = rust.UiLanguage.system;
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

  testWidgets('banner renders localized notice, opens https help_url, and clears on dismiss or disconnect', (
    tester,
  ) async {
    Settings.language.value = rust.UiLanguage.chinese;
    final app = AppState.fixed(_connectedSnapshot());
    String? openedUrl;

    await tester.pumpWidget(
      PrototypeApp(
        notice: Center(
          child: BlockNoticeBanner(
            app: app,
            onOpenHelpUrl: (url) async {
              openedUrl = url;
              return true;
            },
          ),
        ),
      ),
    );
    expect(find.byKey(const ValueKey('block-notice-banner')), findsNothing);

    app.blockNotice.value = _sampleNotice(
      helpUrl: 'https://www.example.test/guides/domain-policy',
    );
    await tester.pumpAndSettle();

    expect(find.byKey(const ValueKey('block-notice-banner')), findsOneWidget);
    expect(find.text('已拦截策略限制域名'), findsOneWidget);
    expect(find.text('该域名已被当前配置文件拦截。'), findsOneWidget);
    expect(find.byKey(const ValueKey('block-notice-learn-more')), findsOneWidget);

    await tester.tap(find.byKey(const ValueKey('block-notice-learn-more')));
    await tester.pump();
    expect(openedUrl, 'https://www.example.test/guides/domain-policy');

    // Dismissing hides the banner.
    await tester.tap(find.byKey(const ValueKey('block-notice-dismiss')));
    await tester.pumpAndSettle();
    expect(find.byKey(const ValueKey('block-notice-banner')), findsNothing);

    // Non-https help_url hides the Learn more button; disconnecting clears the notice.
    app.blockNotice.value = _sampleNotice(helpUrl: 'http://insecure.example.test/help');
    await tester.pumpAndSettle();
    expect(find.byKey(const ValueKey('block-notice-banner')), findsOneWidget);
    expect(find.byKey(const ValueKey('block-notice-learn-more')), findsNothing);

    app.snapshot.value = _connectedSnapshot(phase: rust.UiPhase.off);
    await tester.pumpAndSettle();
    expect(find.byKey(const ValueKey('block-notice-banner')), findsNothing);
  });
}
