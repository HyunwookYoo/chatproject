import 'push_platform.dart';

/// OS consent is distinct from the preference saved for the active account.
class PushPermission {
  PushPermission(this._host);

  final PushHost _host;
  NotificationPermission? current;

  Future<void> refresh() async {
    current = await _host.permission();
  }

  Future<bool> request() async {
    final granted = await _host.requestPermission();
    await refresh();
    return granted;
  }

  Future<void> defer() async {
    await _host.markAsked();
    await refresh();
  }

  Future<bool> ensureGranted() async {
    await refresh();
    if (current == NotificationPermission.granted || await request()) {
      return true;
    }
    await _host.openSettings();
    return false;
  }
}
