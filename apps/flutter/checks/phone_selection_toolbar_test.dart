import 'package:cupertino_ui/cupertino_ui.dart'
    show CupertinoTextSelectionToolbar, CupertinoTextSelectionToolbarButton;
import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';
import 'package:material_ui/material_ui.dart'
    show SelectableText, TextSelectionToolbar, TextSelectionToolbarTextButton;
import 'package:flutter_test/flutter_test.dart';
import 'package:ppvpn_flutter/main.dart';
import 'package:ppvpn_flutter/phone/phone.dart';
import 'package:ppvpn_flutter/sample.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart';

void main() {
  for (final platform in [TargetPlatform.iOS, TargetPlatform.android]) {
    for (final appearance in [UiAppearance.light, UiAppearance.dark]) {
      testWidgets(
        'phone message detail long-press renders localized selection toolbar on $platform ($appearance)',
        (tester) async {
          debugDefaultTargetPlatformOverride = platform;
          tester.view.devicePixelRatio = 2;
          tester.view.physicalSize = const Size(780, 1688);
          final prevAppearance = Settings.appearance.value;
          final prevLanguage = Settings.language.value;
          Settings.appearance.value = appearance;
          Settings.language.value = UiLanguage.chinese;
          samplePage = 'settings';
          addTearDown(() {
            debugDefaultTargetPlatformOverride = null;
            Settings.appearance.value = prevAppearance;
            Settings.language.value = prevLanguage;
            samplePage = null;
            tester.view.reset();
          });

          final app = sampleState();
          final view = app.messages.view;
          view.value = view.value.copyWith(
            items: const [
              UiMessage(
                id: 1,
                title: '系统维护通知',
                content: '这是一段用于验证移动端消息详情长按唤起文本选择菜单的测试正文。',
                category: UiMessageCategory.announcement,
                severity: UiMessageSeverity.normal,
                read: true,
                createdAt: '2026-12-21T00:00:00Z',
              ),
            ],
            loaded: true,
            loading: false,
            total: 1,
          );

          await tester.pumpWidget(PrototypeApp(app: app));
          await tester.pumpAndSettle();
          await tester.tap(find.byType(PhoneBell));
          await tester.pumpAndSettle();
          await tester.tap(find.text('系统维护通知'));
          await tester.pumpAndSettle();

          final selectable = find.byType(SelectableText);
          expect(selectable, findsOneWidget);
          await tester.longPressAt(
            tester.getTopLeft(selectable) + const Offset(48, 12),
          );
          await tester.pumpAndSettle();

          expect(tester.takeException(), isNull);
          expect(find.byType(ErrorWidget), findsNothing);
          if (platform == TargetPlatform.iOS) {
            expect(find.byType(CupertinoTextSelectionToolbar), findsOneWidget);
            expect(
              find.byType(CupertinoTextSelectionToolbarButton),
              findsWidgets,
            );
          } else {
            expect(find.byType(TextSelectionToolbar), findsOneWidget);
            expect(find.byType(TextSelectionToolbarTextButton), findsWidgets);
          }
          await tester.pumpWidget(const SizedBox());
          debugDefaultTargetPlatformOverride = null;
        },
      );
    }
  }
}
