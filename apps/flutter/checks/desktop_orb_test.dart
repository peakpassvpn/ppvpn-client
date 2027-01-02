import 'dart:ui' show PointerDeviceKind;

import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart' show Tooltip;
import 'package:ppvpn_flutter/app_state.dart';
import 'package:ppvpn_flutter/main.dart';
import 'package:ppvpn_flutter/pages/overview.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;
import 'package:ppvpn_flutter/src/rust/frb_generated.dart';
import 'package:ppvpn_flutter/strings.dart';
import 'package:ppvpn_flutter/theme.dart';

Finder _findOrbTooltip(String message) => find.byWidgetPredicate(
  (widget) => widget is Tooltip && widget.message == message,
);

class _OrbRustApi implements RustLibApi {
  final List<String> calls = [];

  @override
  Future<void> crateApiSetConnectionMode({
    required rust.UiConnectionMode mode,
  }) async {
    calls.add('mode:${mode.name}');
  }

  @override
  Future<void> crateApiConnect() async {
    calls.add('connect');
  }

  @override
  Future<void> crateApiDisconnect() async {
    calls.add('disconnect');
  }

  @override
  Future<void> crateApiRetry() async {
    calls.add('retry');
  }

  @override
  Future<void> crateApiEnhancedTakeOver() async {
    calls.add('takeOver');
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

rust.UiSnapshot _snapshot({
  rust.UiPhase phase = rust.UiPhase.off,
  rust.UiConnectionMode mode = rust.UiConnectionMode.enhanced,
  bool serviceInstalled = true,
  bool killSwitchBlocked = false,
}) => rust.UiSnapshot(
  auth: rust.UiAuth.signedIn,
  profile: rust.UiProfile.ready,
  profilePrevious: false,
  phase: phase,
  standardReady: true,
  unread: 0,
  routingMode: rust.UiRoutingMode.rules,
  serviceInstalled: serviceInstalled,
  connectionMode: mode,
  canTakeOver: false,
  suggestCompatible: false,
  apiUnreachable: false,
  killSwitch: killSwitchBlocked,
  killSwitchBlocked: killSwitchBlocked,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final api = _OrbRustApi();
  RustLib.initMock(api: api);

  setUp(() {
    api.calls.clear();
  });

  for (final language in [rust.UiLanguage.chinese, rust.UiLanguage.english]) {
    testWidgets(
      'desktop status orb connects, remembers last mode, disconnects, and disables while busy in $language',
      (tester) async {
        tester.view.physicalSize = Tokens.windowSize;
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        final before = Settings.language.value;
        addTearDown(() => Settings.language.value = before);
        Settings.language.value = language;

        final app = AppState.fixed(_snapshot(), useSystemVpn: false);
        await tester.pumpWidget(
          PrototypeApp(notice: OverviewPage(app: app)),
        );
        await tester.pumpAndSettle();

        final orb = find.byKey(const ValueKey('desktop-status-orb'));
        expect(orb, findsOneWidget);
        expect(tester.widget<Semantics>(orb).properties.button, isTrue);
        expect(tester.widget<Semantics>(orb).properties.enabled, isTrue);
        expect(
          tester
              .widget<MouseRegion>(
                find.descendant(of: orb, matching: find.byType(MouseRegion)).first,
              )
              .cursor,
          SystemMouseCursors.click,
        );
        expect(
          desktopOrbLabel(app, app.snapshot.value),
          S.current('orbConnectEnhanced'),
        );
        expect(_findOrbTooltip(S.current('orbConnectEnhanced')), findsOneWidget);

        // Hovering over the orb renders the localized tooltip overlay cleanly.
        final mouse = await tester.createGesture(kind: PointerDeviceKind.mouse);
        await mouse.addPointer(location: Offset.zero);
        addTearDown(mouse.removePointer);
        await mouse.moveTo(tester.getCenter(orb));
        await tester.pump(const Duration(milliseconds: 400));
        expect(find.text(S.current('orbConnectEnhanced')), findsOneWidget);
        await mouse.moveTo(Offset.zero);
        await tester.pump(const Duration(milliseconds: 100));

        // 1. Clicking while off connects Enhanced Mode by default.
        await tester.tap(orb);
        await tester.pump(const Duration(milliseconds: 120));
        expect(api.calls, ['mode:enhanced', 'connect']);
        api.calls.clear();

        // 2. While busy (connecting), clicking the orb is disabled and sends no action.
        app.snapshot.value = _snapshot(phase: rust.UiPhase.connecting);
        await tester.pump();
        expect(tester.widget<Semantics>(orb).properties.enabled, isFalse);
        expect(
          tester
              .widget<MouseRegion>(
                find.descendant(of: orb, matching: find.byType(MouseRegion)).first,
              )
              .cursor,
          SystemMouseCursors.basic,
        );
        await tester.tap(orb);
        await tester.pump(const Duration(milliseconds: 120));
        expect(api.calls, isEmpty);

        // 3. While connected, clicking the orb disconnects.
        app.snapshot.value = _snapshot(phase: rust.UiPhase.connected);
        await tester.pump();
        expect(
          desktopOrbLabel(app, app.snapshot.value),
          S.current('disconnectBtn'),
        );
        expect(_findOrbTooltip(S.current('disconnectBtn')), findsOneWidget);
        await tester.tap(orb);
        await tester.pump(const Duration(milliseconds: 120));
        expect(api.calls, ['disconnect']);
        api.calls.clear();

        // 4. Switching to Compatible Mode remembers it as the next orb connect mode.
        await app.connectIn(rust.UiConnectionMode.compatible);
        api.calls.clear();
        app.snapshot.value = _snapshot(
          phase: rust.UiPhase.off,
          mode: rust.UiConnectionMode.compatible,
        );
        await tester.pump();
        expect(
          desktopOrbLabel(app, app.snapshot.value),
          S.current('orbConnectCompat'),
        );
        expect(_findOrbTooltip(S.current('orbConnectCompat')), findsOneWidget);
        await tester.tap(orb);
        await tester.pump(const Duration(milliseconds: 120));
        expect(api.calls, ['mode:compatible', 'connect']);

        await tester.pumpWidget(const SizedBox.shrink());
      },
    );
  }

  testWidgets(
    'desktop status orb prompts for service installation before first Enhanced connect',
    (tester) async {
      tester.view.physicalSize = Tokens.windowSize;
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);

      final app = AppState.fixed(
        _snapshot(serviceInstalled: false),
        useSystemVpn: false,
      );
      await tester.pumpWidget(
        PrototypeApp(notice: OverviewPage(app: app)),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.byKey(const ValueKey('desktop-status-orb')));
      await tester.pumpAndSettle();
      expect(find.text(S.current('installT')), findsOneWidget);
      expect(api.calls, isEmpty);

      await tester.tap(find.text(S.current('installGo')));
      await tester.pumpAndSettle();
      expect(api.calls, ['mode:enhanced', 'connect']);

      await tester.pumpWidget(const SizedBox.shrink());
    },
  );
}
