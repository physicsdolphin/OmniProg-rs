# Local modifications

This directory is a modified copy of `windows-reactor` 0.101.0 from the
[windows-rs](https://github.com/microsoft/windows-rs) repository. The upstream
license is MIT OR Apache-2.0; the original `license-mit` and `license-apache-2.0`
files are retained. Modifications are provided under those same terms.

Changes made for OmniProg-rs:

- Added `RichTextRun.foreground` for selectable colored log/detail text.
- Added `RichTextBlock.font_family` for the dual-buffer difference view.
- Added `SymbolIcon.foreground` for colored toolbar icons.
- Added `ComboBox.is_drop_down_open` so search candidates can be opened
  programmatically.
- Changed `VirtualSource` equality to use only `key_revision + len`, allowing the
  application to encode full row render state in `key_revision`.
