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
- Added `ContentDialog.resource_overrides` so the application can restyle the
  dialog's own confirm/cancel buttons via theme resource overrides.
- Added `TextBox.font_size` and `ComboBox.font_size`/`ComboBox.padding` (via
  `Control.FontSizeProperty`/`Control.PaddingProperty`) so compact rows can shrink
  control height and text size together without clipping.
- Added `CheckBox.padding` and `CheckBox.vertical_content_alignment` (via
  `Control.PaddingProperty`/`Control.VerticalContentAlignmentProperty`) so compact
  top-bar checkboxes vertically center their label.
- Application resources now include compact `ComboBoxItemMinHeight` (26) and
  `ComboBoxItemThemePadding` (10,2,10,2) overrides so dropdown candidate rows are
  tighter everywhere.
- `Tooltip::text` wraps at a bounded width (460 DIP) so long hints never clip
  horizontally at the screen edge.
- Changed `VirtualSource` equality to use only `key_revision + len`, allowing the
  application to encode full row render state in `key_revision`.
