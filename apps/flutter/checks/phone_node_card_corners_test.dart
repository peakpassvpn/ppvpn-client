import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ppvpn_flutter/main.dart';
import 'package:ppvpn_flutter/sample.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart';
import 'package:ppvpn_flutter/theme.dart';

UiNode _node(String id, String name, String region) => UiNode(
  id: id,
  name: name,
  exitCountryCode: 'HK',
  exitRegion: region,
  entryLabel: null,
  entryKey: 'standard',
  udp: true,
  lines: const [UiLine(key: 'ep-1', label: 'HK-1')],
);

UiSnapshot _selectNode(UiSnapshot base, String selectedNodeId) => UiSnapshot(
  auth: base.auth,
  deviceCode: base.deviceCode,
  accountName: base.accountName,
  teamName: base.teamName,
  teamId: base.teamId,
  profile: base.profile,
  profilePrevious: base.profilePrevious,
  profileRevision: base.profileRevision,
  expiresAt: base.expiresAt,
  phase: base.phase,
  lineKey: base.lineKey,
  latencyMs: base.latencyMs,
  standardReady: base.standardReady,
  localProxyGeneration: base.localProxyGeneration,
  selectedNodeId: selectedNodeId,
  error: base.error,
  unread: base.unread,
  routingMode: base.routingMode,
  connectionMode: base.connectionMode,
  serviceInstalled: base.serviceInstalled,
  canTakeOver: base.canTakeOver,
  suggestCompatible: base.suggestCompatible,
  apiUnreachable: base.apiUnreachable,
);

BorderRadius? _rowBorderRadius(WidgetTester tester, String id) {
  final row = find.byKey(ValueKey('node-$id'));
  final container = tester.widget<AnimatedContainer>(
    find.descendant(of: row, matching: find.byType(AnimatedContainer)).first,
  );
  return (container.decoration as BoxDecoration?)?.borderRadius
      as BorderRadius?;
}

void main() {
  testWidgets(
    'selected first, middle, last, and single node rows match PhoneCard inner corner radius',
    (tester) async {
      tester.view.devicePixelRatio = 2;
      tester.view.physicalSize = const Size(780, 1688);
      final prevLanguage = Settings.language.value;
      Settings.language.value = UiLanguage.chinese;
      samplePage = 'nodes';
      addTearDown(() {
        Settings.language.value = prevLanguage;
        samplePage = null;
        tester.view.reset();
      });

      final app = sampleState();
      app.nodes.value = [
        _node('hk-1', '香港 01', '亚太'),
        _node('hk-2', '香港 02', '亚太'),
        _node('hk-3', '香港 03', '亚太'),
        _node('us-1', '美西 01', '北美'),
      ];
      app.snapshot.value = _selectNode(app.snapshot.value, 'hk-1');

      await tester.pumpWidget(PrototypeApp(app: app));
      await tester.pumpAndSettle();
      expect(tester.takeException(), isNull);

      const corner = Radius.circular(Tokens.phoneCardRadius - 1);
      expect(
        _rowBorderRadius(tester, 'hk-1'),
        const BorderRadius.vertical(top: corner),
      );
      expect(_rowBorderRadius(tester, 'hk-2'), const BorderRadius.vertical());
      expect(
        _rowBorderRadius(tester, 'hk-3'),
        const BorderRadius.vertical(bottom: corner),
      );
      expect(
        _rowBorderRadius(tester, 'us-1'),
        const BorderRadius.vertical(top: corner, bottom: corner),
      );

      for (final id in ['hk-2', 'hk-3', 'us-1']) {
        app.snapshot.value = _selectNode(app.snapshot.value, id);
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
      }

      await tester.pumpWidget(const SizedBox());
    },
  );
}
