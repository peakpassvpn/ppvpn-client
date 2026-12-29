import 'dart:io';

// Missing build metadata fails closed. ci-build.sh supplies the native
// flavor and this Dart value together.
const androidDistribution = String.fromEnvironment('PPVPN_ANDROID_CHANNEL', defaultValue: 'play');
bool get playDistribution => Platform.isAndroid && androidDistribution != 'apk';
bool get externalPurchases => !Platform.isIOS && !playDistribution;

/// Store-distributed mobile builds without external purchases (iOS App Store
/// and Google Play) retain only sign-in, support and account deletion.
/// Server-provided message links cannot add a payment or storefront entry.
bool permittedStoreLink(String url, String site, {required bool allowExternalPurchases}) {
  return allowExternalPurchases || permittedPlayLink(url, site);
}

bool permittedPlayLink(String url, String site) {
  final uri = Uri.tryParse(url);
  final origin = Uri.tryParse(site);
  if (uri == null || uri.scheme != 'https' || uri.userInfo.isNotEmpty || uri.hasFragment) return false;
  if (origin == null || origin.scheme != 'https' || origin.host.isEmpty || origin.userInfo.isNotEmpty) return false;
  if (uri.host.isEmpty || uri.origin != origin.origin) return false;
  if (uri.path == '/dashboard/device/authorize') {
    try {
      return uri.queryParametersAll.keys.every((key) => key == 'user_code');
    } on FormatException {
      return false;
    }
  }
  return const ['/dashboard/tickets', '/account/delete'].contains(uri.path) && !uri.hasQuery;
}

/// Validates an optional `routing.block_notices[].help_url` link.
///
/// Requires a clean `https://` URL without userinfo, fragments, control
/// characters, or path traversal. On store-distributed mobile builds without
/// external purchases (iOS App Store and Google Play), commercial payment,
/// storefront, pricing, billing, wallet, and subscription paths/hosts are
/// rejected to preserve store guideline compliance.
bool permittedBlockNoticeHelpLink(String url, {required bool allowExternalPurchases}) {
  final trimmed = url.trim();
  if (trimmed.isEmpty || trimmed.contains('#')) return false;
  for (final code in trimmed.codeUnits) {
    if (code <= 0x20 || code == 0x5c) return false;
  }
  final lowerRaw = trimmed.toLowerCase();
  if (!lowerRaw.startsWith('https://')) return false;
  if (lowerRaw.contains('%2f') || lowerRaw.contains('%5c')) return false;

  final afterScheme = lowerRaw.substring('https://'.length);
  final slashIndex = afterScheme.indexOf('/');
  if (slashIndex >= 0) {
    final queryIndex = afterScheme.indexOf('?', slashIndex);
    final rawPath = queryIndex >= 0
        ? afterScheme.substring(slashIndex, queryIndex)
        : afterScheme.substring(slashIndex);
    for (final rawSegment in rawPath.split('/')) {
      if (const {'.', '..', '%2e', '%2e%2e', '.%2e', '%2e.'}.contains(rawSegment)) {
        return false;
      }
    }
  }

  final uri = Uri.tryParse(trimmed);
  if (uri == null ||
      uri.scheme != 'https' ||
      uri.host.isEmpty ||
      uri.userInfo.isNotEmpty ||
      uri.hasFragment ||
      uri.host.startsWith('.') ||
      uri.host.endsWith('.') ||
      uri.host.contains('..')) {
    return false;
  }
  final segments = uri.pathSegments;
  if (segments.any((s) => s == '.' || s == '..')) return false;
  if (allowExternalPurchases) return true;

  final host = uri.host.toLowerCase();
  for (final prefix in const ['pay.', 'billing.', 'checkout.', 'store.', 'shop.']) {
    if (host.startsWith(prefix)) return false;
  }
  const commercialSegments = {
    'pricing',
    'plan',
    'plans',
    'checkout',
    'pay',
    'payment',
    'payments',
    'billing',
    'wallet',
    'subscribe',
    'subscription',
    'subscriptions',
    'purchase',
    'buy',
    'order',
    'orders',
  };
  for (final segment in segments) {
    if (commercialSegments.contains(segment.toLowerCase())) return false;
  }
  return true;
}
