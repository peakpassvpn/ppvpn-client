// Persistent tablet sidebar for PhoneShell when the viewport reaches
// Tokens.tabletBreakpoint (iPad full screen / wide Split View and Android
// tablets). Keeps mobile-only navigation and state boundaries.

import 'package:flutter/widgets.dart';

import '../app_state.dart';
import '../icons.dart';
import '../pages/overview.dart' show isBusy, statusColor, statusTitle;
import '../src/rust/api.dart' as rust;
import '../strings.dart';
import '../theme.dart';
import '../widgets.dart';
import 'phone.dart';

class TabletSidebar extends StatelessWidget {
  const TabletSidebar({
    super.key,
    required this.app,
    required this.snapshot,
    required this.tab,
    required this.onTab,
  });

  final AppState app;
  final rust.UiSnapshot snapshot;
  final PhoneTab tab;
  final ValueChanged<PhoneTab> onTab;

  @override
  Widget build(BuildContext context) {
    final t = Tokens.of(context);
    final s = S.current;
    final pad = MediaQuery.paddingOf(context);
    final node = app.nodeById(snapshot.selectedNodeId);
    final tone = statusColor(t, snapshot);
    final busy = isBusy(snapshot.phase);

    return MediaQuery.withClampedTextScaling(
      maxScaleFactor: Tokens.phoneChromeTextMax,
      child: Container(
        key: const ValueKey('tablet-sidebar'),
        width: Tokens.tabletSidebarWidth + pad.left,
        padding: EdgeInsets.fromLTRB(
          pad.left + 12,
          pad.top + 16,
          12,
          pad.bottom + 16,
        ),
        decoration: BoxDecoration(
          color: t.sidebar,
          border: Border(right: BorderSide(color: t.hair)),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Padding(
              padding: const EdgeInsets.fromLTRB(8, 2, 8, 20),
              child: Row(
                children: [
                  const BrandMark(size: 28),
                  const SizedBox(width: 10),
                  Expanded(
                    child: Text(
                      s('app'),
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: t.phoneTitle.copyWith(
                        fontSize: 19,
                        height: 24 / 19,
                      ),
                    ),
                  ),
                ],
              ),
            ),
            _SidebarItem(
              key: const ValueKey('tablet-nav-overview'),
              label: s('overview'),
              selected: tab == PhoneTab.overview,
              icon: (color, selected) => TabIcon(
                tab: 'overview',
                filled: selected,
                color: color,
                size: 20,
              ),
              onPress: () => onTab(PhoneTab.overview),
            ),
            const SizedBox(height: 4),
            _SidebarItem(
              key: const ValueKey('tablet-nav-nodes'),
              label: s('nodes'),
              selected: tab == PhoneTab.nodes,
              icon: (color, selected) => TabIcon(
                tab: 'nodes',
                filled: selected,
                color: color,
                size: 20,
              ),
              onPress: () => onTab(PhoneTab.nodes),
            ),
            const SizedBox(height: 4),
            _SidebarItem(
              key: const ValueKey('tablet-nav-messages'),
              label: s('messages'),
              semanticsLabel: snapshot.unread > 0
                  ? '${s('messages')}, ${s('unreadN', {'n': '${snapshot.unread}'})}'
                  : s('messages'),
              selected: tab == PhoneTab.messages,
              badge: snapshot.unread,
              icon: (color, _) => Icon(AppIcons.bell, size: 20, color: color),
              onPress: () => onTab(PhoneTab.messages),
            ),
            const SizedBox(height: 4),
            _SidebarItem(
              key: const ValueKey('tablet-nav-me'),
              label: s('me'),
              selected: tab == PhoneTab.me,
              icon: (color, selected) =>
                  TabIcon(tab: 'me', filled: selected, color: color, size: 20),
              onPress: () => onTab(PhoneTab.me),
            ),
            const Spacer(),
            Pressable(
              key: const ValueKey('tablet-status-card'),
              onPress: () => onTab(PhoneTab.overview),
              label: node == null
                  ? statusTitle(snapshot)
                  : '${statusTitle(snapshot)}, ${nodeTitle(node)}',
              radius: Tokens.phoneControlRadius,
              builder: (context, hovered) => AnimatedContainer(
                duration: Tokens.motion(context, Tokens.motionFast),
                curve: Tokens.motionFastCurve,
                padding: const EdgeInsets.symmetric(
                  horizontal: 12,
                  vertical: 10,
                ),
                decoration: BoxDecoration(
                  color: hovered
                      ? Color.alphaBlend(t.phonePress, t.accountCard)
                      : t.accountCard,
                  borderRadius: BorderRadius.circular(
                    Tokens.phoneControlRadius,
                  ),
                  border: Border.all(color: t.hair),
                ),
                child: Row(
                  children: [
                    if (busy)
                      Spinner(color: tone, size: 10)
                    else
                      Container(
                        width: 8,
                        height: 8,
                        decoration: BoxDecoration(
                          color: tone,
                          shape: BoxShape.circle,
                          boxShadow: [
                            BoxShadow(
                              color: tone.withValues(alpha: 0.22),
                              spreadRadius: 3,
                            ),
                          ],
                        ),
                      ),
                    const SizedBox(width: 10),
                    Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          Text(
                            statusTitle(snapshot),
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: t.sectionTitle.copyWith(color: tone),
                          ),
                          if (node != null)
                            Padding(
                              padding: const EdgeInsets.only(top: 1),
                              child: Text(
                                nodeTitle(node),
                                maxLines: 1,
                                overflow: TextOverflow.ellipsis,
                                style: t.note.copyWith(color: t.t2),
                              ),
                            ),
                        ],
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _SidebarItem extends StatelessWidget {
  const _SidebarItem({
    super.key,
    required this.label,
    required this.selected,
    required this.icon,
    required this.onPress,
    this.semanticsLabel,
    this.badge = 0,
  });

  final String label;
  final String? semanticsLabel;
  final bool selected;
  final int badge;
  final Widget Function(Color color, bool selected) icon;
  final VoidCallback onPress;

  @override
  Widget build(BuildContext context) {
    final t = Tokens.of(context);
    final color = selected ? t.accent : t.t2;
    return Pressable(
      onPress: onPress,
      selected: selected,
      label: semanticsLabel ?? label,
      radius: Tokens.phoneControlRadius,
      builder: (context, hovered) => AnimatedContainer(
        duration: Tokens.motion(context, Tokens.motionFast),
        curve: Tokens.motionFastCurve,
        constraints: const BoxConstraints(minHeight: Tokens.phoneControl),
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
        decoration: BoxDecoration(
          color: selected ? t.navSelected : (hovered ? t.hair : null),
          borderRadius: BorderRadius.circular(Tokens.phoneControlRadius),
          border: selected ? Border.all(color: t.hair) : null,
          boxShadow: selected ? t.navSelectedShadow : null,
        ),
        child: Row(
          children: [
            icon(color, selected),
            const SizedBox(width: 10),
            Expanded(
              child: Text(
                label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: t.phoneBody.copyWith(
                  fontSize: 15,
                  height: 20 / 15,
                  color: color,
                  fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
                ),
              ),
            ),
            if (badge > 0) ...[
              const SizedBox(width: 8),
              Container(
                key: const ValueKey('tablet-unread-badge'),
                constraints: const BoxConstraints(minWidth: 20),
                height: 20,
                padding: const EdgeInsets.symmetric(horizontal: 6),
                alignment: Alignment.center,
                decoration: BoxDecoration(
                  color: t.bad,
                  borderRadius: BorderRadius.circular(10),
                ),
                child: Text(
                  badge > 99 ? '99+' : '$badge',
                  style: t.label.copyWith(
                    fontSize: 11,
                    height: 16 / 11,
                    fontWeight: FontWeight.w700,
                    color: t.onBad,
                  ),
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }
}
