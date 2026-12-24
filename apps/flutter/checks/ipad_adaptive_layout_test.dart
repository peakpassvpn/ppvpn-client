// Adaptive iPad / tablet layout regression coverage (#535):
// compact phone (390x844), iPad portrait (820x1180), iPad landscape (1180x820),
// and dynamic Split View / Slide Over transitions (1180 -> 375 -> 1180),
// including NativeChrome tab bar suppression in wide mode and zero overflow.

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:forui/forui.dart';
import 'package:ppvpn_flutter/app_state.dart';
import 'package:ppvpn_flutter/pages/overview.dart' show DesktopSummaryCards;
import 'package:ppvpn_flutter/phone/messages.dart';
import 'package:ppvpn_flutter/phone/native_chrome.dart';
import 'package:ppvpn_flutter/phone/phone.dart';
import 'package:ppvpn_flutter/sample.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;
import 'package:ppvpn_flutter/theme.dart';

Widget _harness({
  required AppState app,
  double textScale = 1.0,
}) => AppearanceScope(
  notifier: Settings.appearance,
  child: WidgetsApp(
    color: Tokens.light.accent,
    debugShowCheckedModeBanner: false,
    localizationsDelegates: appLocalizationsDelegates,
    supportedLocales: FLocalizations.supportedLocales,
    locale: const Locale('zh'),
    pageRouteBuilder: <T>(settings, builder) => PageRouteBuilder<T>(
      settings: settings,
      pageBuilder: (context, _, _) => builder(context),
    ),
    builder: (context, child) => AppThemeScope(
      tokens: Tokens.of(context),
      child: child ?? const SizedBox.shrink(),
    ),
    home: Builder(
      builder: (context) => ColoredBox(
        color: Tokens.of(context).bg,
        child: MediaQuery(
          data: MediaQuery.of(context).copyWith(
            textScaler: TextScaler.linear(textScale),
            disableAnimations: true,
          ),
          child: PhoneShell(app: app),
        ),
      ),
    ),
  ),
);

void _mockPlatformViews(TestWidgetsFlutterBinding binding) {
  final messenger = binding.defaultBinaryMessenger;
  final ids = <int>[];
  messenger.setMockMethodCallHandler(SystemChannels.platform_views, (
    call,
  ) async {
    if (call.method == 'create') {
      final id = (call.arguments as Map)['id'] as int;
      ids.add(id);
      messenger.setMockMethodCallHandler(
        MethodChannel('com.peakpassvpn.ppvpn/native-chrome/$id'),
        (_) async => null,
      );
    }
    return null;
  });
  addTearDown(() {
    messenger.setMockMethodCallHandler(SystemChannels.platform_views, null);
    for (final id in ids) {
      messenger.setMockMethodCallHandler(
        MethodChannel('com.peakpassvpn.ppvpn/native-chrome/$id'),
        null,
      );
    }
  });
}

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();

  setUp(() {
    samplePage = null;
    forcedBrightness = null;
    NativeChrome.enabled = false;
    Settings.language.value = rust.UiLanguage.chinese;
  });

  tearDown(() {
    samplePage = null;
    forcedBrightness = null;
    NativeChrome.enabled = false;
    debugDefaultTargetPlatformOverride = null;
  });

  testWidgets('compact phone width (390x844) preserves bottom tabs', (
    tester,
  ) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(390, 844);
    tester.view.padding = const FakeViewPadding(top: 50, bottom: 34);
    addTearDown(tester.view.reset);

    final app = sampleState();
    await tester.pumpWidget(_harness(app: app));
    await tester.pumpAndSettle();

    expect(find.byKey(const ValueKey('tablet-sidebar')), findsNothing);
    expect(find.byKey(const ValueKey('tab-overview')), findsOneWidget);
    expect(find.byKey(const ValueKey('tab-nodes')), findsOneWidget);
    expect(find.byKey(const ValueKey('tab-me')), findsOneWidget);
    expect(find.byKey(const ValueKey('bell')), findsOneWidget);

    await tester.tap(find.byKey(const ValueKey('tab-nodes')));
    await tester.pumpAndSettle();
    expect(find.byKey(const ValueKey('probe-method')), findsOneWidget);

    await tester.tap(find.byKey(const ValueKey('tab-me')));
    await tester.pumpAndSettle();
    expect(find.byKey(const ValueKey('sign-out')), findsOneWidget);

    await tester.tap(find.byKey(const ValueKey('bell')));
    await tester.pumpAndSettle();
    expect(find.byType(PhoneMessagesPage), findsOneWidget);

    expect(tester.takeException(), isNull);
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump();
  });

  for (final brightness in Brightness.values) {
    for (final scale in [1.0, 1.6]) {
      testWidgets(
        'iPad portrait (820x1180) $brightness text=$scale sidebar and pages',
        (tester) async {
          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = const Size(820, 1180);
          tester.view.padding = const FakeViewPadding(top: 24, bottom: 20);
          addTearDown(tester.view.reset);

          forcedBrightness = brightness;
          final app = sampleState();
          await tester.pumpWidget(_harness(app: app, textScale: scale));
          await tester.pumpAndSettle();

          // Persistent tablet sidebar replaces bottom tab bar.
          expect(find.byKey(const ValueKey('tablet-sidebar')), findsOneWidget);
          expect(find.byKey(const ValueKey('tab-overview')), findsNothing);
          expect(find.byKey(const ValueKey('bell')), findsNothing);
          expect(
            find.byKey(const ValueKey('tablet-unread-badge')),
            findsOneWidget,
          );
          // Mobile-only boundary: no desktop local proxy summary cards.
          expect(find.byType(DesktopSummaryCards), findsNothing);

          // Navigate to Nodes via sidebar and interact with search.
          await tester.tap(find.byKey(const ValueKey('tablet-nav-nodes')));
          await tester.pumpAndSettle();
          expect(find.byKey(const ValueKey('test-all')), findsOneWidget);
          await tester.enterText(find.byType(EditableText), 'Tokyo');
          await tester.pump();
          expect(find.text('Tokyo 01'), findsOneWidget);
          expect(tester.takeException(), isNull);

          // Navigate to Messages via sidebar.
          await tester.tap(find.byKey(const ValueKey('tablet-nav-messages')));
          await tester.pumpAndSettle();
          expect(find.byType(PhoneMessagesPage), findsOneWidget);
          expect(tester.takeException(), isNull);

          // Navigate to Me via sidebar.
          await tester.tap(find.byKey(const ValueKey('tablet-nav-me')));
          await tester.pumpAndSettle();
          expect(find.byKey(const ValueKey('sign-out')), findsOneWidget);
          expect(tester.takeException(), isNull);

          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pump();
        },
      );
    }
  }

  testWidgets(
    'iPad landscape (1180x820) uses wide multi-column layouts and respects SafeArea',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(1180, 820);
      tester.view.padding = const FakeViewPadding(
        left: 44,
        right: 44,
        top: 24,
        bottom: 20,
      );
      addTearDown(tester.view.reset);

      final app = sampleState();
      await tester.pumpWidget(_harness(app: app));
      await tester.pumpAndSettle();

      // Sidebar + two-column overview.
      expect(find.byKey(const ValueKey('tablet-sidebar')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('tablet-overview-two-column')),
        findsOneWidget,
      );
      final sidebarRect = tester.getRect(
        find.byKey(const ValueKey('tablet-sidebar')),
      );
      expect(sidebarRect.width, closeTo(Tokens.tabletSidebarWidth + 44, 0.5));

      // Nodes uses 2-column grid and keeps top-bar actions inside right SafeArea.
      await tester.tap(find.byKey(const ValueKey('tablet-nav-nodes')));
      await tester.pumpAndSettle();
      final testAllRect = tester.getRect(
        find.byKey(const ValueKey('test-all')),
      );
      expect(testAllRect.right, lessThanOrEqualTo(1180 - 44));
      expect(
        find.byKey(
          ValueKey('tablet-nodes-grid-${app.nodes.value.first.exitRegion ?? ''}'),
        ),
        findsOneWidget,
      );

      // Messages uses split master-detail pane and opens detail inline.
      await tester.tap(find.byKey(const ValueKey('tablet-nav-messages')));
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('tablet-messages-split')),
        findsOneWidget,
      );
      final firstMessage = app.messages.view.value.items.first;
      await tester.tap(find.byKey(ValueKey(firstMessage.id)));
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('tablet-messages-split')),
        findsOneWidget,
      );
      // Both the left list preview and the right detail pane display the message.
      expect(find.text(firstMessage.content), findsNWidgets(2));

      // Me uses two-column layout.
      await tester.tap(find.byKey(const ValueKey('tablet-nav-me')));
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('tablet-me-two-column')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('sign-out')), findsOneWidget);

      expect(tester.takeException(), isNull);
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      NativeChrome.enabled = false;
      debugDefaultTargetPlatformOverride = null;
    },
  );

  testWidgets('iPad landscape sign-in uses split layout with zero overflow', (
    tester,
  ) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(1180, 820);
    tester.view.padding = const FakeViewPadding(
      left: 24,
      right: 24,
      top: 24,
      bottom: 20,
    );
    addTearDown(tester.view.reset);

    final base = sampleState().snapshot.value;
    final app = AppState.fixed(
      rust.UiSnapshot(
        auth: rust.UiAuth.signedOut,
        deviceCode: null,
        accountName: null,
        teamName: null,
        teamId: null,
        profile: rust.UiProfile.loading,
        profilePrevious: false,
        profileRevision: null,
        expiresAt: null,
        phase: rust.UiPhase.off,
        lineKey: null,
        latencyMs: null,
        standardReady: false,
        localProxyGeneration: 0,
        selectedNodeId: null,
        error: null,
        unread: 0,
        routingMode: base.routingMode,
        connectionMode: base.connectionMode,
        serviceInstalled: false,
        canTakeOver: false,
        suggestCompatible: false,
        apiUnreachable: false,
      ),
    );
    await tester.pumpWidget(_harness(app: app, textScale: 1.6));
    await tester.pumpAndSettle();

    expect(find.byKey(const ValueKey('tablet-sign-in')), findsOneWidget);
    expect(find.byKey(const ValueKey('sign-in')), findsOneWidget);
    expect(tester.takeException(), isNull);

    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump();
  });

  testWidgets(
    'dynamic Split View / Slide Over resize (1180 -> 375 -> 1180) toggles NativeChrome cleanly',
    (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      NativeChrome.enabled = true;
      _mockPlatformViews(binding);

      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(1180, 820);
      tester.view.padding = const FakeViewPadding(top: 24, bottom: 20);
      addTearDown(tester.view.reset);

      final app = sampleState();
      await tester.pumpWidget(_harness(app: app));
      await tester.pumpAndSettle();

      // Wide tablet state: sidebar shown, bottom NativeChrome UITabBar absent.
      expect(find.byKey(const ValueKey('tablet-sidebar')), findsOneWidget);
      expect(
        tester
            .widgetList<NativeChromeView>(find.byType(NativeChromeView))
            .where((v) => v.kind == 'tabs'),
        isEmpty,
      );

      // Select Messages in wide mode.
      await tester.tap(find.byKey(const ValueKey('tablet-nav-messages')));
      await tester.pumpAndSettle();
      expect(find.byType(PhoneMessagesPage), findsOneWidget);

      // Shrink to Slide Over / compact phone width (375x812).
      tester.view.physicalSize = const Size(375, 812);
      tester.view.padding = const FakeViewPadding(top: 50, bottom: 34);
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('tablet-sidebar')), findsNothing);
      final compactTabs = tester
          .widgetList<NativeChromeView>(find.byType(NativeChromeView))
          .where((v) => v.kind == 'tabs')
          .toList();
      expect(compactTabs, hasLength(1));
      // Compact tab index falls back cleanly to a valid 0..2 index.
      expect(compactTabs.single.configuration['selected'], inInclusiveRange(0, 2));

      // Expand back to iPad landscape (1180x820).
      tester.view.physicalSize = const Size(1180, 820);
      tester.view.padding = const FakeViewPadding(top: 24, bottom: 20);
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('tablet-sidebar')), findsOneWidget);
      expect(
        tester
            .widgetList<NativeChromeView>(find.byType(NativeChromeView))
            .where((v) => v.kind == 'tabs'),
        isEmpty,
      );
      // Messages selection is preserved across the temporary Slide Over collapse.
      expect(find.byType(PhoneMessagesPage), findsOneWidget);
      expect(tester.takeException(), isNull);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      NativeChrome.enabled = false;
      debugDefaultTargetPlatformOverride = null;
    },
  );
}
