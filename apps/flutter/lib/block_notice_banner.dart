// Profile-driven domain block notice banner and localization (#1090).
//
// Displays a non-modal dismissible explanation banner when a rejected domain
// matches `routing.block_notices`, selecting `zh-CN`, `zh-Hant`, or `en` copy
// according to the active client UI language (falling back to `en` and any
// non-empty entry). Renders an optional "Learn more" action strictly for valid
// `https://` help links permitted by the distribution's link policy.

import 'dart:async';
import 'dart:io';
import 'dart:ui' show PlatformDispatcher;

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import 'app_state.dart';
import 'icons.dart';
import 'links.dart';
import 'settings.dart';
import 'src/rust/api.dart' as rust;
import 'strings.dart';
import 'theme.dart';
import 'widgets.dart';

const _pushChannel = MethodChannel('com.peakpassvpn.ppvpn/push');

class BlockNoticeCopy {
  const BlockNoticeCopy({
    required this.title,
    required this.message,
    required this.learnMoreLabel,
  });

  final String title;
  final String message;
  final String learnMoreLabel;
}

/// Resolves localized `title`, `message`, and CTA label for [notice] against
/// the user's [setting] and [systemLocale].
BlockNoticeCopy resolveBlockNoticeCopy(
  rust.UiBlockNotice notice, {
  required rust.UiLanguage setting,
  required Locale systemLocale,
}) {
  final isTraditional = setting == rust.UiLanguage.system &&
      systemLocale.languageCode.toLowerCase() == 'zh' &&
      (systemLocale.scriptCode?.toLowerCase() == 'hant' ||
          const {'TW', 'HK', 'MO'}.contains(systemLocale.countryCode?.toUpperCase()));
  final isChinese = setting == rust.UiLanguage.chinese ||
      (setting == rust.UiLanguage.system && systemLocale.languageCode.toLowerCase() == 'zh');

  String pick(String hant, String cn, String en) {
    final h = hant.trim();
    final c = cn.trim();
    final e = en.trim();
    if (isChinese) {
      if (isTraditional) return h.isNotEmpty ? h : (c.isNotEmpty ? c : e);
      return c.isNotEmpty ? c : (h.isNotEmpty ? h : e);
    }
    return e.isNotEmpty ? e : (c.isNotEmpty ? c : h);
  }

  final learnMore = isChinese
      ? (isTraditional ? '了解詳情' : S.current('learnMore'))
      : 'Learn more';

  return BlockNoticeCopy(
    title: pick(notice.titleZhHant, notice.titleZhCn, notice.titleEn),
    message: pick(notice.messageZhHant, notice.messageZhCn, notice.messageEn),
    learnMoreLabel: learnMore,
  );
}

/// Posts a background desktop OS notification when the window is hidden or
/// minimized while a domain block notice triggers.
Future<void> postDesktopBackgroundBlockNotice(rust.UiBlockNotice notice) async {
  final copy = resolveBlockNoticeCopy(
    notice,
    setting: Settings.language.value,
    systemLocale: PlatformDispatcher.instance.locale,
  );
  if (copy.title.isEmpty && copy.message.isEmpty) return;
  if (Platform.isWindows) {
    try {
      rust.showWindowsToast(
        domain: notice.domain,
        title: copy.title,
        body: copy.message,
      );
    } catch (error) {
      debugPrint('showWindowsToast: $error');
    }
    return;
  }
  if (Platform.isMacOS) {
    try {
      await _pushChannel.invokeMethod<void>('showLocalNotice', {
        'domain': notice.domain,
        'title': copy.title,
        'body': copy.message,
      });
    } on MissingPluginException {
      // Unattached in standalone Dart widget checks.
    } on PlatformException catch (error) {
      debugPrint('showLocalNotice: $error');
    }
  }
}

class BlockNoticeBanner extends StatelessWidget {
  const BlockNoticeBanner({
    super.key,
    required this.app,
    this.padding = EdgeInsets.zero,
    this.onOpenHelpUrl,
  });

  final AppState app;
  final EdgeInsetsGeometry padding;
  final Future<bool> Function(String url)? onOpenHelpUrl;

  @override
  Widget build(BuildContext context) => ValueListenableBuilder(
    valueListenable: app.blockNotice,
    builder: (context, notice, _) => ValueListenableBuilder(
      valueListenable: Settings.language,
      builder: (context, language, _) {
        if (notice == null) return const Reveal(child: null);
        final locale = Localizations.maybeLocaleOf(context) ??
            PlatformDispatcher.instance.locale;
        final copy = resolveBlockNoticeCopy(
          notice,
          setting: language,
          systemLocale: locale,
        );
        if (copy.title.isEmpty && copy.message.isEmpty) {
          return const Reveal(child: null);
        }
        final rawHelp = notice.helpUrl?.trim();
        final helpUrl = rawHelp != null &&
                rawHelp.isNotEmpty &&
                canOpenBlockNoticeHelpUrl(rawHelp)
            ? rawHelp
            : null;
        final t = Tokens.of(context);
        final s = S.current;
        return Reveal(
          id: '${notice.domain}:${notice.atRfc3339}',
          child: Padding(
            padding: padding,
            child: Semantics(
              liveRegion: true,
              child: Container(
                key: const ValueKey('block-notice-banner'),
                padding: const EdgeInsetsDirectional.fromSTEB(14, 10, 8, 10),
                decoration: BoxDecoration(
                  color: t.warnSoft,
                  borderRadius: BorderRadius.circular(Tokens.cardRadius),
                  border: Border.all(color: t.hair),
                ),
                child: Row(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Padding(
                      padding: const EdgeInsets.only(top: 2),
                      child: Icon(AppIcons.info, size: 16, color: t.warn),
                    ),
                    const SizedBox(width: 10),
                    Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          if (copy.title.isNotEmpty)
                            Text(copy.title, style: t.sectionTitle),
                          if (copy.title.isNotEmpty && copy.message.isNotEmpty)
                            const SizedBox(height: 3),
                          if (copy.message.isNotEmpty)
                            Text(
                              copy.message,
                              style: t.body.copyWith(color: t.t2),
                            ),
                          if (helpUrl != null) ...[
                            const SizedBox(height: 8),
                            Button(
                              key: const ValueKey('block-notice-learn-more'),
                              kind: ButtonKind.secondary,
                              label: copy.learnMoreLabel,
                              trailingIcon: AppIcons.arrowUpRight,
                              onPress: () {
                                final opener =
                                    onOpenHelpUrl ?? openBlockNoticeHelpUrl;
                                unawaited(opener(helpUrl));
                              },
                            ),
                          ],
                        ],
                      ),
                    ),
                    const SizedBox(width: 4),
                    Button(
                      key: const ValueKey('block-notice-dismiss'),
                      kind: ButtonKind.icon,
                      icon: AppIcons.x,
                      semanticsLabel: s('close'),
                      onPress: app.dismissBlockNotice,
                    ),
                  ],
                ),
              ),
            ),
          ),
        );
      },
    ),
  );
}
