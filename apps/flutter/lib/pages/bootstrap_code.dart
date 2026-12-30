// Offline Ed25519-signed connection bootstrap code dialog and view (#1098).
//
// Privacy invariant: the system clipboard is NEVER read on app startup, page
// build, dialog open, or foreground resume. `Clipboard.getData` runs strictly
// inside `_pasteFromClipboard()` when the user explicitly taps Paste.

import 'dart:async';

import 'package:flutter/services.dart' show Clipboard;
import 'package:flutter/widgets.dart';
import 'package:forui/forui.dart';

import '../icons.dart';
import '../src/rust/api.dart' as rust;
import '../strings.dart';
import '../theme.dart';
import '../widgets.dart';

Future<void> showBootstrapCodeDialog(BuildContext context) => showFDialog<void>(
  context: context,
  builder: (context, _, animation) => FDialog(
    animation: animation,
    semanticsLabel: S.current('bootstrapTitle'),
    constraints: BoxConstraints(
      maxWidth: 560,
      maxHeight: MediaQuery.sizeOf(context).height * 0.85,
    ),
    builder: (context, _) => SingleChildScrollView(
      key: const ValueKey('bootstrap-code-dialog'),
      padding: Tokens.dialogPadding,
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Semantics(
            header: true,
            child: Text(
              S.current('bootstrapTitle'),
              style: Tokens.of(context).pageTitle,
            ),
          ),
          const SizedBox(height: 12),
          const BootstrapCodeView(),
          const SizedBox(height: 16),
          Align(
            alignment: Alignment.centerRight,
            child: Button(
              key: const ValueKey('bootstrap-close'),
              kind: ButtonKind.secondary,
              label: S.current('close'),
              onPress: () => Navigator.of(context).pop(),
            ),
          ),
        ],
      ),
    ),
  ),
);

/// Entry button shown when the default control plane cannot be reached before
/// sign-in, or inside network troubleshooting. Does not call FFI or touch the
/// clipboard until pressed.
class BootstrapCodeButton extends StatelessWidget {
  const BootstrapCodeButton({
    super.key,
    this.kind = ButtonKind.text,
  });

  final ButtonKind kind;

  @override
  Widget build(BuildContext context) => Button(
    kind: kind,
    label: S.current('bootstrapBtn'),
    onPress: () => unawaited(showBootstrapCodeDialog(context)),
  );
}

class BootstrapCodeView extends StatefulWidget {
  const BootstrapCodeView({super.key});

  @override
  State<BootstrapCodeView> createState() => _BootstrapCodeViewState();
}

class _BootstrapCodeViewState extends State<BootstrapCodeView> {
  final TextEditingController _controller = TextEditingController();
  rust.UiBootstrapStatus? _status;
  bool _applying = false;
  bool _clearing = false;
  String? _feedback;
  bool _isError = false;

  @override
  void initState() {
    super.initState();
    try {
      _status = rust.bootstrapStatus();
    } catch (_) {
      _status = null;
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  bool get _busy => _applying || _clearing;

  /// Explicitly triggered ONLY when the user taps the Paste button.
  Future<void> _pasteFromClipboard() async {
    if (_busy) return;
    final data = await Clipboard.getData(Clipboard.kTextPlain);
    if (!mounted) return;
    final text = data?.text?.trim() ?? '';
    if (text.isEmpty) {
      setState(() {
        _feedback = S.current('bootstrapClipboardEmpty');
        _isError = true;
      });
      return;
    }
    _controller.value = TextEditingValue(
      text: text,
      selection: TextSelection.collapsed(offset: text.length),
    );
    setState(() {
      _feedback = null;
      _isError = false;
    });
  }

  Future<void> _apply() async {
    if (_busy) return;
    final raw = _controller.text.trim();
    if (raw.isEmpty) {
      setState(() {
        _feedback = S.current('bootstrapErrEmpty');
        _isError = true;
      });
      return;
    }
    setState(() {
      _applying = true;
      _feedback = null;
      _isError = false;
    });
    try {
      final res = await rust.applyBootstrapCode(code: raw);
      if (!mounted) return;
      if (res.ok) {
        _controller.clear();
        setState(() {
          _applying = false;
          _status = res.status;
          _feedback = S.current('bootstrapApplied', {
            'r': '${res.status.revision ?? 0}',
          });
          _isError = false;
        });
      } else {
        setState(() {
          _applying = false;
          _status = res.status;
          _feedback = _localizedError(res.error);
          _isError = true;
        });
      }
    } catch (_) {
      if (!mounted) return;
      setState(() {
        _applying = false;
        _feedback = S.current('bootstrapErrInvalid');
        _isError = true;
      });
    }
  }

  Future<void> _clear() async {
    if (_busy) return;
    setState(() {
      _clearing = true;
      _feedback = null;
      _isError = false;
    });
    try {
      final next = await rust.clearBootstrapOverride();
      if (!mounted) return;
      setState(() {
        _clearing = false;
        _status = next;
        _feedback = S.current('bootstrapCleared');
        _isError = false;
      });
    } catch (_) {
      if (!mounted) return;
      setState(() {
        _clearing = false;
        _feedback = S.current('bootstrapErrStorage');
        _isError = true;
      });
    }
  }

  String _localizedError(rust.UiBootstrapErrorKind? kind) {
    final s = S.current;
    return switch (kind) {
      rust.UiBootstrapErrorKind.keyNotConfigured => s('bootstrapErrUnconfigured'),
      rust.UiBootstrapErrorKind.malformedUri => s('bootstrapErrFormat'),
      rust.UiBootstrapErrorKind.unsupportedVersion => s('bootstrapErrVersion'),
      rust.UiBootstrapErrorKind.invalidSignature => s('bootstrapErrSignature'),
      rust.UiBootstrapErrorKind.expired => s('bootstrapErrExpired'),
      rust.UiBootstrapErrorKind.revisionReplayOrRollback => s('bootstrapErrRollback'),
      rust.UiBootstrapErrorKind.revisionBelowMinimum => s('bootstrapErrMinRev'),
      rust.UiBootstrapErrorKind.storageFailed => s('bootstrapErrStorage'),
      rust.UiBootstrapErrorKind.invalidPayload ||
      rust.UiBootstrapErrorKind.invalidTimestamps ||
      rust.UiBootstrapErrorKind.invalidOrigin ||
      null => s('bootstrapErrInvalid'),
    };
  }

  String _statusLine(S s) {
    final status = _status;
    if (status == null || !status.active) {
      return s('bootstrapDefaultState');
    }
    final rev = '${status.revision ?? 0}';
    final date = subscriptionDate(status.expiresAt);
    return date == null
        ? s('bootstrapActiveNoDate', {'r': rev})
        : s('bootstrapActiveState', {'r': rev, 'd': date});
  }

  @override
  Widget build(BuildContext context) {
    final t = Tokens.of(context);
    final s = S.current;
    final active = _status?.active ?? false;
    final feedback = _feedback;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(s('bootstrapIntro'), style: t.sub),
        const SizedBox(height: 12),
        Container(
          key: const ValueKey('bootstrap-status'),
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
          decoration: BoxDecoration(
            color: active ? t.okSoft : t.sunk,
            borderRadius: BorderRadius.circular(8),
          ),
          child: Row(
            children: [
              Icon(
                active ? AppIcons.circleCheck : AppIcons.info,
                size: 16,
                color: active ? t.ok : t.t2,
              ),
              const SizedBox(width: 8),
              Expanded(
                child: Text(
                  _statusLine(s),
                  style: t.note.copyWith(
                    color: active ? t.ok : t.t2,
                    fontWeight: FontWeight.w500,
                  ),
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        TextInput(
          key: const ValueKey('bootstrap-input'),
          label: s('bootstrapInputLabel'),
          controller: _controller,
          submitOnBlur: false,
          placeholder: s('bootstrapPlaceholder'),
          invalid: _isError,
          onChanged: (_) {
            if (_feedback != null) {
              setState(() {
                _feedback = null;
                _isError = false;
              });
            }
          },
          onSubmit: (_) => unawaited(_apply()),
        ),
        const SizedBox(height: 12),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          crossAxisAlignment: WrapCrossAlignment.center,
          children: [
            Button(
              key: const ValueKey('bootstrap-apply'),
              kind: ButtonKind.primary,
              height: Tokens.controlHeight,
              label: _applying ? s('bootstrapApplying') : s('bootstrapApply'),
              onPress: _busy ? null : () => unawaited(_apply()),
            ),
            Button(
              key: const ValueKey('bootstrap-paste'),
              kind: ButtonKind.secondary,
              height: Tokens.controlHeight,
              icon: AppIcons.copy,
              label: s('bootstrapPaste'),
              onPress: _busy ? null : () => unawaited(_pasteFromClipboard()),
            ),
            if (active)
              Button(
                key: const ValueKey('bootstrap-clear'),
                kind: ButtonKind.secondary,
                height: Tokens.controlHeight,
                label: _clearing ? s('bootstrapClearing') : s('bootstrapClear'),
                onPress: _busy ? null : () => unawaited(_clear()),
              ),
          ],
        ),
        if (feedback != null) ...[
          const SizedBox(height: 10),
          Semantics(
            liveRegion: true,
            child: Text(
              feedback,
              key: const ValueKey('bootstrap-feedback'),
              style: t.note.copyWith(color: _isError ? t.bad : t.ok),
            ),
          ),
        ],
      ],
    );
  }
}
