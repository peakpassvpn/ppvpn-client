// Store-channel empty-state copy (Apple 3.1.3(b) / Play Payments) and
// Android first-connect VPN prominent disclosure (Play VpnService policy, #473).

import 'package:material_ui/material_ui.dart' show MaterialApp;
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ppvpn_flutter/app_state.dart';
import 'package:ppvpn_flutter/pages/overview.dart';
import 'package:ppvpn_flutter/phone/overview.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;
import 'package:ppvpn_flutter/src/rust/frb_generated.dart';
import 'package:ppvpn_flutter/strings.dart';
import 'package:ppvpn_flutter/vpn.dart';

class _FakeBridge implements RustLibApi {
  rust.UiSettings saved = const rust.UiSettings(
    appearance: rust.UiAppearance.system,
    language: rust.UiLanguage.chinese,
    apiOverride: '',
    vpnDisclosureAccepted: false,
  );
  int saves = 0;
  int connects = 0;

  void reset() {
    saved = const rust.UiSettings(
      appearance: rust.UiAppearance.system,
      language: rust.UiLanguage.chinese,
      apiOverride: '',
      vpnDisclosureAccepted: false,
    );
    saves = 0;
    connects = 0;
  }

  @override
  rust.UiSettings crateApiLoadSettings() => saved;

  @override
  bool crateApiApiOverrideAllowed() => false;

  @override
  String crateApiAppVersion() => '0.7.10';

  @override
  void crateApiSaveSettings({required rust.UiSettings settings}) {
    saves++;
    saved = settings;
  }

  @override
  Future<void> crateApiConnect() async {
    connects++;
  }

  @override
  Future<void> crateApiDisconnect() async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

rust.UiSnapshot _snapshot({
  rust.UiProfile profile = rust.UiProfile.ready,
  String? expiresAt,
}) => rust.UiSnapshot(
  auth: rust.UiAuth.signedIn,
  profile: profile,
  profilePrevious: false,
  expiresAt: expiresAt,
  phase: rust.UiPhase.off,
  standardReady: true,
  unread: 0,
  routingMode: rust.UiRoutingMode.rules,
  serviceInstalled: false,
  connectionMode: rust.UiConnectionMode.enhanced,
  canTakeOver: false,
  suggestCompatible: false,
  apiUnreachable: false,
);

/// Advances real-async MethodChannel round-trips (prepare -> start -> connect),
/// Pressable's 80 ms press timer, and the 120 ms dialog transition without
/// waiting on PhoneOverview's repeating status pill animation.
Future<void> _flushUi(WidgetTester tester) async {
  await tester.pump();
  await tester.runAsync(() => Future<void>.delayed(const Duration(milliseconds: 20)));
  await tester.pump(const Duration(milliseconds: 250));
  await tester.runAsync(() => Future<void>.delayed(const Duration(milliseconds: 20)));
  await tester.pump();
}

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  const vpnChannel = MethodChannel('com.peakpassvpn.ppvpn/vpn');
  final bridge = _FakeBridge();

  setUpAll(() {
    RustLib.initMock(api: bridge);
  });

  late List<String> vpnCalls;

  setUp(() {
    bridge.reset();
    vpnCalls = <String>[];
    Settings.load();
    SystemVpn.state.value = VpnState.off;
    SystemVpn.permissionDenied.value = false;
    SystemVpn.requestDisclosure = null;
    binding.defaultBinaryMessenger.setMockMethodCallHandler(vpnChannel, (
      call,
    ) async {
      vpnCalls.add(call.method);
      if (call.method == 'prepare') return true;
      if (call.method == 'start') SystemVpn.state.value = VpnState.on;
      if (call.method == 'stop') SystemVpn.state.value = VpnState.off;
      return null;
    });
  });

  tearDown(() {
    SystemVpn.requestDisclosure = null;
    SystemVpn.cancelPending();
    SystemVpn.state.value = VpnState.off;
    binding.defaultBinaryMessenger.setMockMethodCallHandler(vpnChannel, null);
    Settings.language.value = rust.UiLanguage.system;
    Settings.vpnDisclosureAccepted.value = false;
  });

  group('store-channel LimitedAccess copy', () {
    for (final language in [rust.UiLanguage.chinese, rust.UiLanguage.english]) {
      test('store channels omit buy/renew prompts ($language)', () {
        Settings.language.value = language;
        final noSub = LimitedAccess.of(
          _snapshot(profile: rust.UiProfile.noSubscription),
          allowExternalPurchases: false,
        )!;
        final expiredWithDate = LimitedAccess.of(
          _snapshot(
            profile: rust.UiProfile.subscriptionExpired,
            expiresAt: DateTime(2026, 9, 1, 12).toUtc().toIso8601String(),
          ),
          allowExternalPurchases: false,
        )!;
        final expiredNoDate = LimitedAccess.of(
          _snapshot(profile: rust.UiProfile.subscriptionExpired),
          allowExternalPurchases: false,
        )!;

        for (final text in [
          noSub.description,
          expiredWithDate.description,
          expiredNoDate.description,
        ]) {
          expect(text, isNot(contains('购买')));
          expect(text, isNot(contains('续费')));
          expect(text.toLowerCase(), isNot(contains('buy')));
          expect(text.toLowerCase(), isNot(contains('renew')));
        }
        expect(noSub.description, S.current('noSubStoreD'));
        expect(
          expiredWithDate.description,
          S.current('expiredStoreD', {'d': '2026-09-01'}),
        );
        expect(expiredNoDate.description, S.current('expiredNoDateStoreD'));

        // Non-store channels keep the direct copy.
        final directNoSub = LimitedAccess.of(
          _snapshot(profile: rust.UiProfile.noSubscription),
          allowExternalPurchases: true,
        )!;
        expect(directNoSub.description, S.current('noSubD'));

        // Unused 'buy' key is removed from both dictionaries.
        expect(S.current('buy'), 'buy');
      });
    }
  });

  group('Android first-connect VPN disclosure', () {
    testWidgets(
      'shows disclosure before prepare on Android; cancel skips prepare; continue persists and connects',
      (tester) async {
        Settings.language.value = rust.UiLanguage.chinese;
        final app = AppState.fixed(_snapshot(), useSystemVpn: true);
        await tester.pumpWidget(
          MaterialApp(
            home: PhoneOverview(
              app: app,
              bell: const SizedBox.shrink(),
              onNodes: () {},
            ),
          ),
        );

        // First tap opens disclosure without invoking VpnService.prepare.
        await tester.tap(find.byKey(const ValueKey('connect')));
        await _flushUi(tester);
        expect(find.byKey(const ValueKey('vpn-disclosure-dialog')), findsOneWidget);
        expect(find.text(S.current('vpnDisclosureT')), findsOneWidget);
        expect(find.text(S.current('vpnDisclosureD')), findsOneWidget);
        expect(vpnCalls, isEmpty);

        // Cancel closes dialog cleanly without calling prepare or raising errors.
        await tester.tap(find.byKey(const ValueKey('vpn-disclosure-cancel')));
        await _flushUi(tester);
        expect(find.byKey(const ValueKey('vpn-disclosure-dialog')), findsNothing);
        expect(vpnCalls, isEmpty);
        expect(bridge.connects, 0);
        expect(bridge.saves, 0);
        expect(Settings.vpnDisclosureAccepted.value, isFalse);
        expect(SystemVpn.permissionDenied.value, isFalse);
        expect(app.actionError.value, isNull);

        // Second tap + Continue persists acceptance and proceeds to prepare -> start -> connect.
        await tester.tap(find.byKey(const ValueKey('connect')));
        await _flushUi(tester);
        expect(find.byKey(const ValueKey('vpn-disclosure-dialog')), findsOneWidget);
        await tester.tap(find.byKey(const ValueKey('vpn-disclosure-continue')));
        await _flushUi(tester);

        expect(Settings.vpnDisclosureAccepted.value, isTrue);
        expect(bridge.saves, 1);
        expect(bridge.saved.vpnDisclosureAccepted, isTrue);
        expect(vpnCalls, ['prepare', 'start']);
        expect(bridge.connects, 1);

        // Subsequent connects skip the disclosure dialog.
        vpnCalls.clear();
        SystemVpn.state.value = VpnState.off;
        await tester.tap(find.byKey(const ValueKey('connect')));
        await _flushUi(tester);
        expect(find.byKey(const ValueKey('vpn-disclosure-dialog')), findsNothing);
        expect(vpnCalls, ['prepare', 'start']);
        expect(bridge.connects, 2);

        await tester.runAsync(() => SystemVpn.stop());
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump();
      },
      variant: TargetPlatformVariant.only(TargetPlatform.android),
    );

    testWidgets(
      'iOS skips Android VPN disclosure and calls prepare directly',
      (tester) async {
        Settings.language.value = rust.UiLanguage.english;
        final app = AppState.fixed(_snapshot(), useSystemVpn: true);
        await tester.pumpWidget(
          MaterialApp(
            home: PhoneOverview(
              app: app,
              bell: const SizedBox.shrink(),
              onNodes: () {},
            ),
          ),
        );

        await tester.tap(find.byKey(const ValueKey('connect')));
        await _flushUi(tester);
        expect(find.byKey(const ValueKey('vpn-disclosure-dialog')), findsNothing);
        expect(vpnCalls, ['prepare', 'start']);
        expect(bridge.connects, 1);
        expect(Settings.vpnDisclosureAccepted.value, isFalse);

        await tester.runAsync(() => SystemVpn.stop());
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump();
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    testWidgets(
      'SystemVpn.connect respects requestDisclosure hook on Android',
      (tester) async {
        var prompts = 0;
        var allow = false;
        SystemVpn.requestDisclosure = () async {
          prompts++;
          return allow;
        };
        final app = AppState.fixed(_snapshot(), useSystemVpn: true);

        await tester.runAsync(() => app.connect());
        expect(prompts, 1);
        expect(vpnCalls, isEmpty);
        expect(SystemVpn.permissionDenied.value, isFalse);

        allow = true;
        await tester.runAsync(() => app.connect());
        expect(prompts, 2);
        expect(Settings.vpnDisclosureAccepted.value, isTrue);
        expect(vpnCalls, ['prepare', 'start']);
        expect(bridge.connects, 1);
        await tester.runAsync(() => SystemVpn.stop());
      },
      variant: TargetPlatformVariant.only(TargetPlatform.android),
    );
  });
}
