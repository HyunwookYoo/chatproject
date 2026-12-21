import '../src/rust/api/push.dart' show PushPlatform;
import 'push_client.dart';
import 'push_platform.dart';

class PushTokens {
  PushTokens(this._host, this._client);

  final PushHost _host;
  final PushClient _client;

  /// The longest wait for the OS token (Android's Firebase `getToken` can
  /// hang offline or without Play Services). A token missed here comes at the
  /// next start or resume, or from Kotlin's `onNewToken`.
  static const tokenWait = Duration(seconds: 5);

  Future<String?> current() =>
      _host.token().timeout(tokenWait, onTimeout: () => null);

  Future<void> deliver(PushPlatform? platform, String? token) async {
    if (platform == null || token == null || token.isEmpty) return;
    await _client.setToken(platform, token);
  }
}
