// Profile-driven domain block notice localization and desktop OS local
// notification delivery (#1090, #1107).
//
// Selects `zh-CN`, `zh-Hant`, or `en` copy according to the active client UI
// language (falling back to `en` and any non-empty entry) and posts a quiet
// OS local notification on macOS and Windows whenever a rejected connection
// matches `routing.block_notices`.

import 'dart:io';
import 'dart:ui' show Locale, PlatformDispatcher;

import 'package:flutter/foundation.dart' show debugPrint;
import 'package:flutter/services.dart';

import 'settings.dart';
import 'src/rust/api.dart' as rust;
import 'strings.dart';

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

/// Posts a desktop OS local notification on macOS or Windows whenever a domain
/// block notice triggers (whether the desktop window is visible or hidden).
Future<void> postDesktopBlockNotice(
  rust.UiBlockNotice notice, {
  MethodChannel? channel,
  bool? isWindowsOverride,
  bool? isMacOSOverride,
  void Function({
    required String domain,
    required String title,
    required String body,
  })? windowsToast,
}) async {
  final copy = resolveBlockNoticeCopy(
    notice,
    setting: Settings.language.value,
    systemLocale: PlatformDispatcher.instance.locale,
  );
  if (copy.title.isEmpty && copy.message.isEmpty) return;
  final isWindows = isWindowsOverride ?? Platform.isWindows;
  final isMacOS = isMacOSOverride ?? Platform.isMacOS;
  if (isWindows) {
    try {
      final showToast = windowsToast ?? rust.showWindowsToast;
      showToast(
        domain: notice.domain,
        title: copy.title,
        body: copy.message,
      );
    } catch (error) {
      debugPrint('showWindowsToast: $error');
    }
    return;
  }
  if (isMacOS) {
    try {
      await (channel ?? _pushChannel).invokeMethod<void>('showLocalNotice', {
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
