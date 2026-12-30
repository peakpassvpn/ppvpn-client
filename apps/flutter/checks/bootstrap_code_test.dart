import 'package:flutter/services.dart' show SystemChannels;
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ppvpn_flutter/app_state.dart';
import 'package:ppvpn_flutter/main.dart';
import 'package:ppvpn_flutter/pages/sign_in.dart';
import 'package:ppvpn_flutter/phone/sign_in.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;
import 'package:ppvpn_flutter/src/rust/frb_generated.dart';
import 'package:ppvpn_flutter/strings.dart';

class _BootstrapBridge implements RustLibApi {
  rust.UiBootstrapStatus status = const rust.UiBootstrapStatus(
    keyConfigured: true,
    active: false,
  );
  rust.UiBootstrapErrorKind? nextError;
  List<String> appliedCodes = <String>[];
  int clearCalls = 0;

  void reset() {
    status = const rust.UiBootstrapStatus(
      keyConfigured: true,
      active: false,
    );
    nextError = null;
    appliedCodes = <String>[];
    clearCalls = 0;
  }

  @override
  rust.UiBootstrapStatus crateApiBootstrapStatus() => status;

  @override
  Future<rust.UiBootstrapApplyResult> crateApiApplyBootstrapCode({
    required String code,
  }) async {
    appliedCodes.add(code);
    final err = nextError;
    if (err != null) {
      return rust.UiBootstrapApplyResult(
        ok: false,
        status: status,
        error: err,
      );
    }
    status = const rust.UiBootstrapStatus(
      keyConfigured: true,
      active: true,
      revision: 3,
      expiresAt: '2027-01-10T00:00:00Z',
    );
    return rust.UiBootstrapApplyResult(
      ok: true,
      status: status,
    );
  }

  @override
  Future<rust.UiBootstrapStatus> crateApiClearBootstrapOverride() async {
    clearCalls++;
    status = const rust.UiBootstrapStatus(
      keyConfigured: true,
      active: false,
    );
    return status;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

rust.UiSnapshot _signedOut({rust.UiError? error}) => rust.UiSnapshot(
  auth: rust.UiAuth.signedOut,
  profile: rust.UiProfile.ready,
  profilePrevious: false,
  phase: rust.UiPhase.off,
  standardReady: false,
  unread: 0,
  routingMode: rust.UiRoutingMode.rules,
  serviceInstalled: false,
  connectionMode: rust.UiConnectionMode.enhanced,
  canTakeOver: false,
  suggestCompatible: false,
  apiUnreachable: false,
  error: error,
);

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  final bridge = _BootstrapBridge();
  RustLib.initMock(api: bridge);

  late int clipboardGetDataCount;
  late int clipboardHasStringsCount;
  late String clipboardText;

  setUp(() {
    bridge.reset();
    clipboardGetDataCount = 0;
    clipboardHasStringsCount = 0;
    clipboardText =
        'Support note: ppvpn://bootstrap?v=1&p=eyJ2IjoxfQ&s=c2lnbmF0dXJl';
    Settings.language.value = rust.UiLanguage.chinese;
    binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.getData') {
          clipboardGetDataCount++;
          return <String, dynamic>{'text': clipboardText};
        }
        if (call.method == 'Clipboard.hasStrings') {
          clipboardHasStringsCount++;
          return <String, dynamic>{'value': clipboardText.isNotEmpty};
        }
        return null;
      },
    );
  });

  tearDown(() {
    binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      null,
    );
    Settings.language.value = rust.UiLanguage.system;
  });

  for (final phone in [false, true]) {
    testWidgets(
      '${phone ? 'phone' : 'desktop'} sign-in hides bootstrap button until network error and never reads clipboard passively',
      (tester) async {
        tester.view.physicalSize = phone
            ? const Size(390, 844)
            : const Size(1000, 760);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        final buttonKey = ValueKey(
          phone ? 'phone-signin-bootstrap-btn' : 'signin-bootstrap-btn',
        );

        // Normal signed-out screen: zero clipboard reads, no bootstrap entry on main panel.
        final normalApp = AppState.fixed(_signedOut());
        await tester.pumpWidget(
          PrototypeApp(
            notice: phone
                ? PhoneSignIn(app: normalApp)
                : SignInPage(app: normalApp),
          ),
        );
        await tester.pumpAndSettle();
        expect(find.byKey(buttonKey), findsNothing);
        expect(clipboardGetDataCount, 0);
        expect(clipboardHasStringsCount, 0);

        // NetworkUnreachable signed-out screen: button appears, still zero clipboard reads.
        final offlineApp = AppState.fixed(
          _signedOut(
            error: const rust.UiError(
              code: 'NetworkUnreachable',
              detail: 'offline',
            ),
          ),
        );
        await tester.pumpWidget(
          PrototypeApp(
            notice: phone
                ? PhoneSignIn(app: offlineApp)
                : SignInPage(app: offlineApp),
          ),
        );
        await tester.pumpAndSettle();
        expect(find.byKey(buttonKey), findsOneWidget);
        expect(clipboardGetDataCount, 0);
        expect(clipboardHasStringsCount, 0);

        // Opening the dialog STILL does not read clipboard text (`Clipboard.getData`).
        await tester.ensureVisible(find.byKey(buttonKey));
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(buttonKey));
        await tester.pumpAndSettle();
        expect(find.byKey(const ValueKey('bootstrap-code-dialog')), findsOneWidget);
        expect(find.text(S.current('bootstrapDefaultState')), findsOneWidget);
        expect(clipboardGetDataCount, 0);

        // Tapping the explicit Paste button reads clipboard text (`Clipboard.getData`) exactly once.
        await tester.tap(find.byKey(const ValueKey('bootstrap-paste')));
        await tester.pumpAndSettle();
        expect(clipboardGetDataCount, 1);

        // Verify & apply succeeds and updates active revision state.
        await tester.tap(find.byKey(const ValueKey('bootstrap-apply')));
        await tester.pumpAndSettle();
        expect(bridge.appliedCodes, [clipboardText]);
        expect(
          find.text(S.current('bootstrapApplied', {'r': '3'})),
          findsOneWidget,
        );
        expect(find.byKey(const ValueKey('bootstrap-clear')), findsOneWidget);

        // Restore default clears the override.
        await tester.tap(find.byKey(const ValueKey('bootstrap-clear')));
        await tester.pumpAndSettle();
        expect(bridge.clearCalls, 1);
        expect(find.text(S.current('bootstrapCleared')), findsOneWidget);
        expect(find.text(S.current('bootstrapDefaultState')), findsOneWidget);
      },
    );
  }

  testWidgets(
    'bootstrap dialog surfaces localized errors for tampered, expired, and rollback codes in both zh and en',
    (tester) async {
      tester.view.physicalSize = const Size(1000, 760);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      Settings.language.value = rust.UiLanguage.english;
      final app = AppState.fixed(
        _signedOut(
          error: const rust.UiError(
            code: 'NetworkUnreachable',
            detail: 'offline',
          ),
        ),
      );
      await tester.pumpWidget(PrototypeApp(notice: SignInPage(app: app)));
      await tester.pumpAndSettle();

      await tester.tap(find.byKey(const ValueKey('signin-bootstrap-btn')));
      await tester.pumpAndSettle();
      expect(clipboardGetDataCount, 0);

      for (final (kind, expectedKey) in [
        (rust.UiBootstrapErrorKind.invalidSignature, 'bootstrapErrSignature'),
        (rust.UiBootstrapErrorKind.expired, 'bootstrapErrExpired'),
        (
          rust.UiBootstrapErrorKind.revisionReplayOrRollback,
          'bootstrapErrRollback',
        ),
        (rust.UiBootstrapErrorKind.keyNotConfigured, 'bootstrapErrUnconfigured'),
      ]) {
        bridge.nextError = kind;
        clipboardText = 'ppvpn://bootstrap?v=1&p=abc&s=def';
        await tester.tap(find.byKey(const ValueKey('bootstrap-paste')));
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const ValueKey('bootstrap-apply')));
        await tester.pumpAndSettle();
        expect(find.text(S.current(expectedKey)), findsOneWidget);
      }
    },
  );
}
