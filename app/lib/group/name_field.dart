import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

/// What the core takes for the title of a group and for a name in one, in bytes of UTF-8.
const titleBytes = 128;
const nameBytes = 64;

/// The input for a title or a name. What the core would refuse never gets in: control characters,
/// line breaks, the characters that turn the direction of text, and more bytes than fit.
class NameField extends StatelessWidget {
  const NameField({
    super.key,
    required this.controller,
    required this.label,
    required this.maxBytes,
    this.helper,
    this.autofocus = false,
  });
  final TextEditingController controller;
  final String label;
  final int maxBytes;
  final String? helper;
  final bool autofocus;

  @override
  Widget build(BuildContext context) => TextField(
    controller: controller,
    autofocus: autofocus,
    decoration: InputDecoration(
      labelText: label,
      helperText: helper,
      helperMaxLines: 5,
    ),
    inputFormatters: [
      FilteringTextInputFormatter.deny(
        RegExp(r'[\u0000-\u001f\u007f-\u009f\u2028-\u202e\u2066-\u2069]'),
      ),
      _ByteLimit(maxBytes),
    ],
  );
}

/// The name as it is sent, or null while there is none or it is too long.
String? nameOf(TextEditingController controller, int maxBytes) {
  final name = controller.text.trim();
  return name.isEmpty || utf8.encode(name).length > maxBytes ? null : name;
}

class _ByteLimit extends TextInputFormatter {
  _ByteLimit(this.max);
  final int max;

  @override
  TextEditingValue formatEditUpdate(
    TextEditingValue oldValue,
    TextEditingValue newValue,
  ) {
    if (utf8.encode(newValue.text).length <= max) return newValue;
    if (newValue.composing.isValid && !newValue.composing.isCollapsed) {
      // Some platforms lose the syllable that is being put together when it is cut, so there it is
      // cut when it is done, as Flutter's own limit does.
      return LengthLimitingTextInputFormatter.getDefaultMaxLengthEnforcement() ==
              MaxLengthEnforcement.enforced
          ? oldValue
          : newValue;
    }
    final kept = StringBuffer();
    var bytes = 0;
    for (final character in newValue.text.characters) {
      bytes += utf8.encode(character).length;
      if (bytes > max) break;
      kept.write(character);
    }
    final text = kept.toString();
    int within(int offset) => offset > text.length ? text.length : offset;
    return TextEditingValue(
      text: text,
      selection: newValue.selection.copyWith(
        baseOffset: within(newValue.selection.baseOffset),
        extentOffset: within(newValue.selection.extentOffset),
      ),
    );
  }
}
