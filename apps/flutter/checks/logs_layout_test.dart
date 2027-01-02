// Fixed log fixtures: no client, tunnel, file polling or external actions.
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:forui/forui.dart';
import 'package:ppvpn_flutter/pages/logs.dart';
import 'package:ppvpn_flutter/phone/phone.dart';
import 'package:ppvpn_flutter/sample.dart';
import 'package:ppvpn_flutter/settings.dart';
import 'package:ppvpn_flutter/src/rust/api.dart' as rust;
import 'package:ppvpn_flutter/strings.dart';
import 'package:ppvpn_flutter/theme.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() async {
    await (FontLoader(
      'PPVPN Material',
    )..addFont(rootBundle.load('assets/fonts/MaterialSymbols.ttf'))).load();
    await (FontLoader('PPVPN Material Filled')
          ..addFont(rootBundle.load('assets/fonts/MaterialSymbolsFilled.ttf')))
        .load();
    final inter = FontLoader('packages/forui/Inter')
      ..addFont(rootBundle.load('packages/forui/assets/fonts/inter/Inter.ttf'));
    final mono = FontLoader('JetBrains Mono')
      ..addFont(rootBundle.load('assets/fonts/JetBrainsMono-Regular.ttf'));
    final icons = FontLoader('packages/forui_lucide/ForuiLucideIcons')
      ..addFont(rootBundle.load('packages/forui_lucide/assets/lucide.ttf'));
    final path = Platform.environment['PPVPN_UI_TEST_CJK_FONT'];
    if (path == null || !File(path).existsSync()) {
      throw StateError('PPVPN_UI_TEST_CJK_FONT must point to a real CJK font.');
    }
    final cjk = FontLoader('PingFang SC')
      ..addFont(File(path).readAsBytes().then(ByteData.sublistView));
    await Future.wait([inter.load(), mono.load(), icons.load(), cjk.load()]);
  });
  for (final size in [
    const Size(320, 568),
    const Size(375, 812),
    const Size(820, 1180),
  ]) {
    for (final scale in [1.0, 1.6]) {
      for (final language in [
        rust.UiLanguage.chinese,
        rust.UiLanguage.english,
      ]) {
        for (final brightness in Brightness.values) {
          testWidgets('logs $size text=$scale $language $brightness', (
            tester,
          ) async {
            tester.view.devicePixelRatio = 1;
            tester.view.physicalSize = size;
            tester.view.padding = const FakeViewPadding(top: 50, bottom: 34);
            addTearDown(tester.view.reset);
            samplePage = 'logs';
            forcedBrightness = brightness;
            Settings.language.value = language;
            final s = S.current;
            await tester.pumpWidget(
              AppearanceScope(
                notifier: Settings.appearance,
                child: WidgetsApp(
                  color: Tokens.light.accent,
                  localizationsDelegates: FLocalizations.localizationsDelegates,
                  supportedLocales: FLocalizations.supportedLocales,
                  locale: s.locale,
                  pageRouteBuilder: <T>(settings, builder) =>
                      PageRouteBuilder<T>(
                        settings: settings,
                        pageBuilder: (context, _, __) => builder(context),
                      ),
                  home: Builder(
                    builder: (context) {
                      final t = Tokens.of(context);
                      return MediaQuery(
                        data: MediaQuery.of(context).copyWith(
                          textScaler: TextScaler.linear(scale),
                          disableAnimations: true,
                        ),
                        child: FTheme(
                          data: t.forui,
                          child: DefaultTextStyle(
                            style: t.body,
                            child: PhoneScaffold(
                              title: s('logs'),
                              back: true,
                              child: const LogsPage(),
                            ),
                          ),
                        ),
                      );
                    },
                  ),
                ),
              ),
            );
            await tester.pump(const Duration(milliseconds: 300));
            expect(tester.takeException(), isNull);
            final choice = find.text('${s('client')} · ${s('today')}');
            final following = find.text(s('following'));
            for (final control in [choice, following]) {
              expect(control, findsOneWidget);
              final rect = tester.getRect(control);
              expect(rect.left, greaterThanOrEqualTo(16));
              expect(rect.right, lessThanOrEqualTo(size.width - 16));
              expect(
                tester.renderObject<RenderParagraph>(control).didExceedMaxLines,
                isFalse,
              );
            }
            final path = find.textContaining(
              logFileName(LogKind.client, LogDay.today, sampleLogDate),
            );
            expect(path, findsOneWidget);
            expect(
              tester.getRect(path).bottom,
              lessThanOrEqualTo(size.height - 34),
            );
            expect(find.text(sampleLogLines.first), findsOneWidget);
            if (size.width == 320 && scale == 1.6) {
              await tester.tap(choice);
              await tester.pump(const Duration(milliseconds: 300));
              expect(tester.takeException(), isNull);
              await tester.tapAt(Offset(4, size.height - 40));
              await tester.pump(const Duration(milliseconds: 300));
              expect(tester.takeException(), isNull);
            }
            await tester.drag(find.byType(ListView), const Offset(0, -200));
            await tester.pump();
            expect(tester.takeException(), isNull);
          });
        }
      }
    }
  }

  testWidgets('desktop service logs can be selected in menu and reveal path', (
    tester,
  ) async {
    addTearDown(() => samplePage = null);
    samplePage = 'logs';
    forcedBrightness = Brightness.light;
    Settings.language.value = rust.UiLanguage.english;
    final s = S.current;

    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(960, 720);
    addTearDown(tester.view.reset);

    await tester.pumpWidget(
      AppearanceScope(
        notifier: Settings.appearance,
        child: WidgetsApp(
          color: Tokens.light.accent,
          localizationsDelegates: FLocalizations.localizationsDelegates,
          supportedLocales: FLocalizations.supportedLocales,
          locale: s.locale,
          pageRouteBuilder: <T>(settings, builder) => PageRouteBuilder<T>(
            settings: settings,
            pageBuilder: (context, _, __) => builder(context),
          ),
          home: Builder(
            builder: (context) {
              final t = Tokens.of(context);
              return MediaQuery(
                data: MediaQuery.of(context).copyWith(disableAnimations: true),
                child: FTheme(
                  data: t.forui,
                  child: DefaultTextStyle(
                    style: t.body,
                    child: const LogsPage(
                      clientLogDirOverride: '/var/tmp/client-logs',
                      serviceLogDirOverride: '/var/tmp/service-logs',
                    ),
                  ),
                ),
              );
            },
          ),
        ),
      ),
    );
    await tester.pump(const Duration(milliseconds: 300));
    expect(tester.takeException(), isNull);

    await tester.tap(find.text('${s('client')} · ${s('today')}'));
    await tester.pump(const Duration(milliseconds: 300));
    expect(find.text(s('enhancedCore')), findsOneWidget);
    expect(find.text(s('serviceLog')), findsOneWidget);

    await tester.tap(find.text(s('enhancedCore')));
    await tester.pump(const Duration(milliseconds: 300));
    expect(
      find.text('/var/tmp/service-logs${Platform.pathSeparator}ppvpn-core.log'),
      findsOneWidget,
    );

    await tester.tap(find.text(s('enhancedCore')).first);
    await tester.pump(const Duration(milliseconds: 300));
    await tester.tap(find.text(s('serviceLog')));
    await tester.pump(const Duration(milliseconds: 300));
    expect(
      find.text(
        '/var/tmp/service-logs${Platform.pathSeparator}ppvpn-service.log',
      ),
      findsOneWidget,
    );
  });

  test('LogTail tails rotated service log files read-only', () async {
    final temp = await Directory.systemTemp.createTemp('ppvpn-service-tail-');
    addTearDown(() async {
      if (await temp.exists()) await temp.delete(recursive: true);
    });
    for (final (kind, expectedName, sampleLine) in [
      (
        ServiceLogKind.enhancedCore,
        'ppvpn-core.log',
        'enhanced core tun started',
      ),
      (
        ServiceLogKind.service,
        'ppvpn-service.log',
        'privileged service ready',
      ),
      (
        ServiceLogKind.tunnelCore,
        'ppvpn-core.log',
        'mobile packet tunnel core ready',
      ),
      (
        ServiceLogKind.tunnelHost,
        'tunnel-host.log',
        'started: ppvpn-core mobile tunnel host',
      ),
    ]) {
      expect(serviceLogFileName(kind), expectedName);
      final file = File('${temp.path}${Platform.pathSeparator}$expectedName');
      await file.writeAsString('$sampleLine\n');
      final tail = LogTail(file.path);
      final (:lines, :reset) = await tail.poll();
      expect(reset, isFalse);
      expect(lines, [sampleLine]);
    }
  });

  for (final platform in [TargetPlatform.iOS, TargetPlatform.android]) {
    for (final language in [rust.UiLanguage.chinese, rust.UiLanguage.english]) {
      testWidgets(
        'mobile tunnel logs can be selected on phone layout ($platform $language)',
        (tester) async {
          final prevLanguage = Settings.language.value;
          debugDefaultTargetPlatformOverride = platform;
          samplePage = 'logs';
          forcedBrightness = Brightness.light;
          Settings.language.value = language;
          addTearDown(() {
            debugDefaultTargetPlatformOverride = null;
            samplePage = null;
            forcedBrightness = null;
            Settings.language.value = prevLanguage;
            tester.view.reset();
          });
          final s = S.current;
          final sep = Platform.pathSeparator;

          // Verify default mobile `<app_dir>/tunnel-state/logs` derivation from `<app_dir>/logs`.
          expect(
            defaultServiceLogDir(clientLogDir: '/var/tmp/mobile-app${sep}logs'),
            '/var/tmp/mobile-app${sep}tunnel-state${sep}logs',
          );

          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = const Size(375, 812);
          tester.view.padding = const FakeViewPadding(top: 50, bottom: 34);

          Widget buildMobileLogs({String? serviceLogDirOverride}) {
            return AppearanceScope(
              notifier: Settings.appearance,
              child: WidgetsApp(
                color: Tokens.light.accent,
                localizationsDelegates: FLocalizations.localizationsDelegates,
                supportedLocales: FLocalizations.supportedLocales,
                locale: s.locale,
                pageRouteBuilder: <T>(settings, builder) => PageRouteBuilder<T>(
                  settings: settings,
                  pageBuilder: (context, _, __) => builder(context),
                ),
                home: Builder(
                  builder: (context) {
                    final t = Tokens.of(context);
                    return MediaQuery(
                      data: MediaQuery.of(
                        context,
                      ).copyWith(disableAnimations: true),
                      child: FTheme(
                        data: t.forui,
                        child: DefaultTextStyle(
                          style: t.body,
                          child: PhoneScaffold(
                            title: s('logs'),
                            back: true,
                            child: LogsPage(
                              clientLogDirOverride:
                                  '/var/tmp/mobile-app${sep}logs',
                              serviceLogDirOverride: serviceLogDirOverride,
                            ),
                          ),
                        ),
                      ),
                    );
                  },
                ),
              ),
            );
          }

          // 1. Explicit `serviceLogDirOverride` on phone layout.
          await tester.pumpWidget(
            buildMobileLogs(
              serviceLogDirOverride: '/var/tmp/mobile-tunnel-logs',
            ),
          );
          await tester.pump(const Duration(milliseconds: 300));
          expect(tester.takeException(), isNull);

          // Desktop file-manager reveal buttons must never appear on mobile.
          for (final key in ['revealMac', 'revealWin', 'revealLinux']) {
            expect(find.text(s(key)), findsNothing);
          }

          await tester.tap(find.text('${s('client')} · ${s('today')}'));
          await tester.pump(const Duration(milliseconds: 300));
          expect(find.text(s('tunnelCore')), findsOneWidget);
          expect(find.text(s('tunnelHost')), findsOneWidget);
          expect(find.text(s('serviceLog')), findsNothing);

          await tester.tap(find.text(s('tunnelCore')));
          await tester.pump(const Duration(milliseconds: 300));
          expect(
            find.text('/var/tmp/mobile-tunnel-logs${sep}ppvpn-core.log'),
            findsOneWidget,
          );

          await tester.tap(find.text(s('tunnelCore')).first);
          await tester.pump(const Duration(milliseconds: 300));
          await tester.tap(find.text(s('tunnelHost')));
          await tester.pump(const Duration(milliseconds: 300));
          expect(
            find.text('/var/tmp/mobile-tunnel-logs${sep}tunnel-host.log'),
            findsOneWidget,
          );

          // 2. Default `<app_dir>/tunnel-state/logs` derivation without override.
          await tester.pumpWidget(const SizedBox());
          await tester.pumpWidget(buildMobileLogs());
          await tester.pump(const Duration(milliseconds: 300));
          await tester.tap(find.text('${s('client')} · ${s('today')}'));
          await tester.pump(const Duration(milliseconds: 300));
          await tester.tap(find.text(s('tunnelHost')));
          await tester.pump(const Duration(milliseconds: 300));
          expect(
            find.text(
              '/var/tmp/mobile-app${sep}tunnel-state${sep}logs${sep}tunnel-host.log',
            ),
            findsOneWidget,
          );

          await tester.pumpWidget(const SizedBox());
          debugDefaultTargetPlatformOverride = null;
        },
      );
    }
  }
}
