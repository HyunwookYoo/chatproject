import 'package:flutter/widgets.dart';

/// Whether the screen of `context` is the one the person looks at. Ask before a late answer opens or
/// closes anything: a screen stays mounted while it closes and under another one, and the navigator
/// acts on whatever is on top.
bool isOnTop(BuildContext context) =>
    context.mounted && ModalRoute.of(context)?.isCurrent == true;

/// Closes the screen of `context` after a late answer, wherever it is by now.
void closeScreen(BuildContext context) {
  final route = ModalRoute.of(context);
  if (route == null || !route.isActive) return;
  final navigator = Navigator.of(context);
  route.isCurrent ? navigator.pop() : navigator.removeRoute(route);
}
