/// Reads something as often as it changes, but never twice at once: whoever asks during a read gets
/// one more read after it.
class Reread {
  Reread(this._read);
  final Future<void> Function() _read;
  bool _again = false;
  Future<void>? _running;

  /// Done when what is true at this call has been read.
  Future<void> call() {
    _again = true;
    return _running ??= _run();
  }

  Future<void> _run() async {
    try {
      while (_again) {
        _again = false;
        await _read();
      }
    } finally {
      _running = null;
    }
  }
}
