import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ppvpn_flutter/app_state.dart';
import 'package:ppvpn_flutter/connection_failure.dart';
import 'package:ppvpn_flutter/main.dart';
import 'package:ppvpn_flutter/pages/overview.dart';
import 'package:ppvpn_flutter/pages/settings.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;
import 'package:ppvpn_flutter/strings.dart';
import 'package:ppvpn_flutter/tray.dart';

rust.UiSnapshot _snapshot({
  rust.UiPhase phase = rust.UiPhase.off,
  rust.UiConnectionMode mode = rust.UiConnectionMode.enhanced,
  bool killSwitch = false,
  bool killSwitchBlocked = false,
  rust.UiContended? contended,
  rust.UiError? error,
}) => rust.UiSnapshot(
  auth: rust.UiAuth.signedIn,
  profile: rust.UiProfile.ready,
  profilePrevious: false,
  phase: phase,
  standardReady: true,
  unread: 0,
  routingMode: rust.UiRoutingMode.rules,
  serviceInstalled: true,
  connectionMode: mode,
  canTakeOver: false,
  suggestCompatible: false,
  contended: contended,
  apiUnreachable: false,
  killSwitch: killSwitch,
  killSwitchBlocked: killSwitchBlocked,
  error: error,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('kill switch failure codes map cleanly and sanitize reports', () {
    expect(
      enhancedFailureMessage(
        'ServiceIncompatible',
        'KILL_SWITCH_UNSUPPORTED: legacy service',
      ),
      'fr_killSwitchUnsupported',
    );
    expect(
      enhancedFailureMessage(
        'ConnectFailed',
        'KILL_SWITCH_ARM_FAILED: pfctl permission denied',
      ),
      'fr_killSwitchArmFailed',
    );
    expect(
      enhancedFailureMessage('ConnectFailed', 'KILL_SWITCH_RESTORED_BLOCKED'),
      'd_killSwitchRestored',
    );
    final report = enhancedFailureReport(
      version: '0.8.0',
      platform: 'macos',
      code: 'ServiceIncompatible',
      detail: 'KILL_SWITCH_UNSUPPORTED: internal path /tmp/secret',
    );
    expect(report, contains('reason=KILL_SWITCH_UNSUPPORTED'));
    expect(report, isNot(contains('/tmp/secret')));
  });

  test('tray exposes blocked status title and dual recovery actions', () {
    final before = Settings.language.value;
    addTearDown(() => Settings.language.value = before);

    for (final lang in [rust.UiLanguage.chinese, rust.UiLanguage.english]) {
      Settings.language.value = lang;
      final blockedError = _snapshot(
        phase: rust.UiPhase.error,
        killSwitch: true,
        killSwitchBlocked: true,
        error: const rust.UiError(code: 'ConnectFailed', detail: 'CORE_STOPPED: exited'),
      );
      expect(trayStatusTitle(blockedError), S.current('h_killSwitchBlocked'));
      expect(
        trayKillSwitchActions(blockedError).map((a) => (a.id, a.label)).toList(),
        [
          ('disconnect', S.current('disconnectRestore')),
          ('retry', S.current('retryNow')),
        ],
      );

      final blockedReconnecting = _snapshot(
        phase: rust.UiPhase.reconnecting,
        killSwitch: true,
        killSwitchBlocked: true,
      );
      expect(
        trayStatusTitle(blockedReconnecting),
        S.current('h_killSwitchBlocked'),
      );
      expect(
        trayKillSwitchActions(blockedReconnecting).map((a) => a.id).toList(),
        ['disconnect'],
      );

      final idle = _snapshot(phase: rust.UiPhase.off, killSwitch: true);
      expect(trayKillSwitchActions(idle), isEmpty);
    }
  });

  for (final language in [rust.UiLanguage.chinese, rust.UiLanguage.english]) {
    testWidgets('settings renders Kill Switch toggle off by default in $language', (tester) async {
      tester.view.physicalSize = const Size(800, 900);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final before = Settings.language.value;
      addTearDown(() => Settings.language.value = before);
      Settings.language.value = language;

      final app = AppState.fixed(_snapshot(killSwitch: false));
      await tester.pumpWidget(PrototypeApp(notice: SettingsPage(app: app)));
      await tester.pumpAndSettle();

      expect(find.text(S.current('killSwitch')), findsOneWidget);
      expect(find.text(S.current('killSwitchD')), findsOneWidget);
      expect(find.byKey(const ValueKey('switch-kill-switch')), findsOneWidget);
      expect(tester.takeException(), isNull);
    });

    testWidgets('blocked Error shows dual Disconnect (Restore Network) and Retry Now actions in $language', (tester) async {
      tester.view.physicalSize = const Size(760, 760);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final before = Settings.language.value;
      addTearDown(() => Settings.language.value = before);
      Settings.language.value = language;
      Settings.version = '0.8.0';

      final snapshot = _snapshot(
        phase: rust.UiPhase.error,
        killSwitch: true,
        killSwitchBlocked: true,
        error: const rust.UiError(code: 'ConnectFailed', detail: 'CORE_STOPPED: exited'),
      );
      final app = AppState.fixed(snapshot);
      expect(statusTitle(snapshot), S.current('h_killSwitchBlocked'));
      expect(enhancedDetail(snapshot), S.current('d_killSwitchBlocked'));

      final card = ProblemCard.of(app, snapshot);
      expect(card, isNotNull);
      await tester.pumpWidget(PrototypeApp(notice: Center(child: card!)));
      await tester.pumpAndSettle();

      expect(find.text(S.current('h_killSwitchBlocked')), findsOneWidget);
      expect(find.text(S.current('d_killSwitchBlocked')), findsOneWidget);
      expect(find.byKey(const ValueKey('kill-switch-disconnect')), findsOneWidget);
      expect(find.byKey(const ValueKey('kill-switch-retry')), findsOneWidget);
      expect(find.text(S.current('disconnectRestore')), findsOneWidget);
      expect(find.text(S.current('retryNow')), findsOneWidget);
      expect(tester.takeException(), isNull);
    });

    testWidgets('blocked Contended (routes taken) shows restored/contended copy and dual actions in $language', (tester) async {
      tester.view.physicalSize = const Size(760, 760);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final before = Settings.language.value;
      addTearDown(() => Settings.language.value = before);
      Settings.language.value = language;

      final snapshot = _snapshot(
        phase: rust.UiPhase.contended,
        killSwitch: true,
        killSwitchBlocked: true,
        contended: rust.UiContended.routesTaken,
      );
      final app = AppState.fixed(snapshot);
      final card = ProblemCard.of(app, snapshot);
      expect(card, isNotNull);
      await tester.pumpWidget(PrototypeApp(notice: Center(child: card!)));
      await tester.pumpAndSettle();

      expect(find.text(S.current('h_killSwitchBlocked')), findsOneWidget);
      expect(find.text(S.current('d_killSwitchContended')), findsOneWidget);
      expect(find.text(S.current('disconnectRestore')), findsOneWidget);
      expect(find.text(S.current('retryNow')), findsOneWidget);
      expect(tester.takeException(), isNull);
    });
  }
}
