// SPDX-License-Identifier: GPL-3.0-or-later
// Minimal Qt 6 helper for the Linux backend: applies the workbench charcoal
// palette to the native Fusion style and tags a few semantic buttons with
// stylesheet accents while keeping native QPushButton behaviour.

#include <QApplication>
#include <QEvent>
#include <QKeyEvent>
#include <QLineEdit>
#include <QObject>
#include <QColor>
#include <QCursor>
#include <QFont>
#include <QPalette>
#include <QPixmap>
#include <QIcon>
#include <QPushButton>
#include <QPlainTextEdit>
#include <QTextEdit>
#include <QStyleFactory>
#include <QStyleHints>
#include <QGuiApplication>
#include <QWidget>
#include <QWindow>

namespace {

QColor rgb(int r, int g, int b) { return QColor(r, g, b); }

bool g_dark = true;

} // namespace
extern "C" bool omniprog_qt_system_dark() {
    if (!QApplication::instance())
        return true;
#if QT_VERSION >= QT_VERSION_CHECK(6, 5, 0)
    const Qt::ColorScheme scheme = QGuiApplication::styleHints()->colorScheme();
    if (scheme == Qt::ColorScheme::Light)
        return false;
    if (scheme == Qt::ColorScheme::Dark)
        return true;
#endif
    const QColor window = QApplication::palette().color(QPalette::Window);
    return window.lightness() < 128;
}

extern "C" void omniprog_qt_apply_theme(bool dark) {
    if (!QApplication::instance())
        return;
    g_dark = dark;

    // Keep a single native Qt style (Fusion) so control shapes stay square and
    // identical across desktops; colours mirror theme.rs for the active mode.
    if (auto *fusion = QStyleFactory::create("Fusion"))
        QApplication::setStyle(fusion);

    QFont ui("Noto Sans CJK SC");
    ui.setPointSize(10);
    QApplication::setFont(ui);

    QPalette p;
    if (dark) {
        p.setColor(QPalette::Window, rgb(27, 29, 32));
        p.setColor(QPalette::WindowText, rgb(230, 233, 236));
        p.setColor(QPalette::Base, rgb(21, 23, 26));
        p.setColor(QPalette::AlternateBase, rgb(35, 38, 42));
        p.setColor(QPalette::ToolTipBase, rgb(44, 48, 53));
        p.setColor(QPalette::ToolTipText, rgb(230, 233, 236));
        p.setColor(QPalette::Text, rgb(230, 233, 236));
        p.setColor(QPalette::Button, rgb(44, 48, 53));
        p.setColor(QPalette::ButtonText, rgb(230, 233, 236));
        p.setColor(QPalette::BrightText, rgb(255, 255, 255));
        p.setColor(QPalette::Link, rgb(95, 168, 232));
        p.setColor(QPalette::LinkVisited, rgb(134, 193, 242));
        p.setColor(QPalette::Highlight, rgb(36, 64, 96));
        p.setColor(QPalette::HighlightedText, rgb(255, 255, 255));
        p.setColor(QPalette::PlaceholderText, rgb(102, 112, 123));
        p.setColor(QPalette::Light, rgb(76, 83, 92));
        p.setColor(QPalette::Midlight, rgb(58, 63, 69));
        p.setColor(QPalette::Mid, rgb(44, 48, 53));
        p.setColor(QPalette::Dark, rgb(35, 38, 42));
        p.setColor(QPalette::Shadow, rgb(15, 16, 18));

        p.setColor(QPalette::Disabled, QPalette::WindowText, rgb(102, 112, 123));
        p.setColor(QPalette::Disabled, QPalette::Text, rgb(102, 112, 123));
        p.setColor(QPalette::Disabled, QPalette::ButtonText, rgb(102, 112, 123));
        p.setColor(QPalette::Disabled, QPalette::Base, rgb(27, 30, 34));
        p.setColor(QPalette::Disabled, QPalette::Button, rgb(35, 38, 42));
        p.setColor(QPalette::Disabled, QPalette::Highlight, rgb(58, 63, 69));
        p.setColor(QPalette::Disabled, QPalette::HighlightedText, rgb(138, 146, 156));
    } else {
        p.setColor(QPalette::Window, rgb(241, 242, 244));
        p.setColor(QPalette::WindowText, rgb(27, 29, 32));
        p.setColor(QPalette::Base, rgb(255, 255, 255));
        p.setColor(QPalette::AlternateBase, rgb(232, 234, 238));
        p.setColor(QPalette::ToolTipBase, rgb(255, 255, 255));
        p.setColor(QPalette::ToolTipText, rgb(27, 29, 32));
        p.setColor(QPalette::Text, rgb(27, 29, 32));
        p.setColor(QPalette::Button, rgb(232, 234, 238));
        p.setColor(QPalette::ButtonText, rgb(27, 29, 32));
        p.setColor(QPalette::BrightText, rgb(255, 255, 255));
        p.setColor(QPalette::Link, rgb(31, 111, 178));
        p.setColor(QPalette::LinkVisited, rgb(68, 75, 84));
        p.setColor(QPalette::Highlight, rgb(207, 226, 245));
        p.setColor(QPalette::HighlightedText, rgb(21, 26, 32));
        p.setColor(QPalette::PlaceholderText, rgb(139, 147, 157));
        p.setColor(QPalette::Light, rgb(255, 255, 255));
        p.setColor(QPalette::Midlight, rgb(246, 247, 249));
        p.setColor(QPalette::Mid, rgb(207, 211, 217));
        p.setColor(QPalette::Dark, rgb(174, 181, 191));
        p.setColor(QPalette::Shadow, rgb(120, 126, 134));

        p.setColor(QPalette::Disabled, QPalette::WindowText, rgb(139, 147, 157));
        p.setColor(QPalette::Disabled, QPalette::Text, rgb(139, 147, 157));
        p.setColor(QPalette::Disabled, QPalette::ButtonText, rgb(139, 147, 157));
        p.setColor(QPalette::Disabled, QPalette::Base, rgb(246, 247, 249));
        p.setColor(QPalette::Disabled, QPalette::Button, rgb(236, 238, 241));
        p.setColor(QPalette::Disabled, QPalette::Highlight, rgb(210, 214, 220));
        p.setColor(QPalette::Disabled, QPalette::HighlightedText, rgb(120, 127, 136));
    }

    QApplication::setPalette(p);
    // QToolTip does not always inherit the Fusion palette (especially on X11
    // desktops that force a system tooltip style), so keep it in the same
    // square, theme-matched surface as the workbench.
    if (dark) {
        qApp->setStyleSheet(
            "QToolTip { background-color: #2c3035; color: #e6e9ec;"
            " border: 1px solid #4c535c; border-radius: 2px; padding: 4px 6px; }");
    } else {
        qApp->setStyleSheet(
            "QToolTip { background-color: #ffffff; color: #1b1d20;"
            " border: 1px solid #aeb5bf; border-radius: 2px; padding: 4px 6px; }");
    }
}

extern "C" void omniprog_qt_set_min_size(void *window, int width, int height) {
    auto *widget = static_cast<QWidget *>(window);
    if (!widget)
        return;
    widget->setMinimumSize(width, height);
}

extern "C" void omniprog_qt_set_window_icon(void *window, const unsigned char *data, int len) {
    auto *widget = static_cast<QWidget *>(window);
    if (!widget || !data || len <= 0)
        return;
    QPixmap pixmap;
    if (!pixmap.loadFromData(data, static_cast<uint>(len), "PNG"))
        return;
    const QIcon icon(pixmap);
    widget->setWindowIcon(icon);
    if (QApplication::instance())
        QApplication::setWindowIcon(icon);
}

extern "C" void omniprog_qt_set_always_on_top(void *window, bool on) {
    auto *widget = static_cast<QWidget *>(window);
    if (!widget)
        return;
    const bool visible = widget->isVisible();
    widget->setWindowFlag(Qt::WindowStaysOnTopHint, on);
    if (visible)
        widget->show();
}

extern "C" bool omniprog_qt_cursor_pos(double *x, double *y) {
    if (!QApplication::instance() || !x || !y)
        return false;
    const QPoint pos = QCursor::pos();
    *x = static_cast<double>(pos.x());
    *y = static_cast<double>(pos.y());
    return true;
}

extern "C" bool omniprog_qt_left_button_down() {
    if (!QApplication::instance())
        return false;
    return (QApplication::mouseButtons() & Qt::LeftButton) != 0;
}

extern "C" void omniprog_qt_focus_widget(void *widget) {
    auto *w = static_cast<QWidget *>(widget);
    if (!w)
        return;
    w->setFocus(Qt::OtherFocusReason);
}

// Winio's CheckBox wrapper does not expose a font API. Compact option
// checkboxes share one row, so the shim shrinks only their label font while
// keeping the application's UI family and the native checkbox palette,
// disabled state and hit-testing intact.
extern "C" void omniprog_qt_style_checkbox(void *widget, bool compact) {
    auto *box = static_cast<QWidget *>(widget);
    if (!box)
        return;
    QFont font = QApplication::font();
    if (compact)
        font.setPointSizeF(8.0);
    box->setFont(font);
}

extern "C" void omniprog_qt_style_button(void *widget, int kind) {
    auto *button = static_cast<QPushButton *>(widget);
    if (!button || kind <= 0)
        return;

    // 1 primary (accent), 2 neutral, 3 subdued, 4 danger outline.
    // All kinds share the same square geometry and compact padding.
    const char *style = nullptr;
    if (g_dark) {
        switch (kind) {
        case 1:
            style = "QPushButton { background-color: #5fa8e8; color: #0d1822;"
                    " border: 1px solid #4b93d0; border-radius: 2px;"
                    " padding: 1px 9px; font-weight: 600; }"
                    "QPushButton:hover { background-color: #78b6ee; }"
                    "QPushButton:pressed { background-color: #4a95d8; }"
                    "QPushButton:disabled { background-color: #2c3035; color: #66707b;"
                    " border-color: #3a3f45; }";
            break;
        case 2:
            style = "QPushButton { background-color: #2c3035; color: #e6e9ec;"
                    " border: 1px solid #4c535c; border-radius: 2px; padding: 1px 9px; }"
                    "QPushButton:hover { background-color: #3a4047; border-color: #5b636d; }"
                    "QPushButton:pressed { background-color: #23262a; }"
                    "QPushButton:disabled { background-color: #202327; color: #66707b;"
                    " border-color: #30353b; }";
            break;
        case 3:
            style = "QPushButton { background-color: #23262a; color: #b9c0c8;"
                    " border: 1px solid #3a3f45; border-radius: 2px; padding: 1px 9px; }"
                    "QPushButton:hover { background-color: #2c3035; border-color: #4c535c;"
                    " color: #e6e9ec; }"
                    "QPushButton:pressed { background-color: #1b1d20; }"
                    "QPushButton:disabled { background-color: #23262a; color: #66707b;"
                    " border-color: #30353b; }";
            break;
        case 4:
            style = "QPushButton { background-color: #2c3035; color: #ff8276;"
                    " border: 1px solid #6e4a44; border-radius: 2px; padding: 1px 9px; }"
                    "QPushButton:hover { background-color: #3c2a28; border-color: #ff8276; }"
                    "QPushButton:pressed { background-color: #4a2824; }"
                    "QPushButton:disabled { background-color: #23262a; color: #8e6864;"
                    " border-color: #3a3332; }";
            break;
        default:
            break;
        }
    } else {
        switch (kind) {
        case 1:
            style = "QPushButton { background-color: #1f6fb2; color: #ffffff;"
                    " border: 1px solid #195d96; border-radius: 2px;"
                    " padding: 1px 9px; font-weight: 600; }"
                    "QPushButton:hover { background-color: #2a7ec4; }"
                    "QPushButton:pressed { background-color: #185b93; }"
                    "QPushButton:disabled { background-color: #e8eaee; color: #8b939d;"
                    " border-color: #cfd3d9; }";
            break;
        case 2:
            style = "QPushButton { background-color: #e8eaee; color: #1b1d20;"
                    " border: 1px solid #aeb5bf; border-radius: 2px; padding: 1px 9px; }"
                    "QPushButton:hover { background-color: #dde1e7; border-color: #98a1ad; }"
                    "QPushButton:pressed { background-color: #d2d7de; }"
                    "QPushButton:disabled { background-color: #f2f3f5; color: #8b939d;"
                    " border-color: #d8dce2; }";
            break;
        case 3:
            style = "QPushButton { background-color: #ffffff; color: #444b54;"
                    " border: 1px solid #cfd3d9; border-radius: 2px; padding: 1px 9px; }"
                    "QPushButton:hover { background-color: #e8eaee; border-color: #aeb5bf;"
                    " color: #1b1d20; }"
                    "QPushButton:pressed { background-color: #dde1e7; }"
                    "QPushButton:disabled { background-color: #f5f6f7; color: #8b939d;"
                    " border-color: #dfe2e7; }";
            break;
        case 4:
            style = "QPushButton { background-color: #ffffff; color: #aa241c;"
                    " border: 1px solid #be827c; border-radius: 2px; padding: 1px 9px; }"
                    "QPushButton:hover { background-color: #f0dedc; border-color: #b3261e; }"
                    "QPushButton:pressed { background-color: #e8c8c4; }"
                    "QPushButton:disabled { background-color: #f5f6f7; color: #966e6a;"
                    " border-color: #dfd0ce; }";
            break;
        default:
            break;
        }
    }
    if (style)
        button->setStyleSheet(style);
}

extern "C" void omniprog_qt_focus_and_select(void *widget) {
    auto *w = static_cast<QWidget *>(widget);
    if (!w)
        return;
    w->setFocus(Qt::ShortcutFocusReason);
    if (auto *edit = qobject_cast<QLineEdit *>(w))
        edit->selectAll();
}

extern "C" bool omniprog_qt_text_input_focused() {
    if (!QApplication::instance())
        return false;
    QWidget *w = QApplication::focusWidget();
    if (!w)
        return false;
    return qobject_cast<QLineEdit *>(w) || qobject_cast<QTextEdit *>(w) ||
           qobject_cast<QPlainTextEdit *>(w) || w->inherits("QAbstractSpinBox");
}

namespace {

// Winio's native Edit wrapper only exposes text changes, so the search box
// installs this focused-event filter to preserve the legacy Enter-to-find
// action without replacing Qt's native QLineEdit/IME handling.
class SearchEnterFilter final : public QObject {
  public:
    SearchEnterFilter(QWidget *parent, void (*callback)())
        : QObject(parent), callback_(callback) {}

  protected:
    bool eventFilter(QObject *obj, QEvent *event) override {
        if (event->type() == QEvent::KeyPress && callback_) {
            auto *key = static_cast<QKeyEvent *>(event);
            const bool enter = key->key() == Qt::Key_Return ||
                               key->key() == Qt::Key_Enter;
            if (enter && !key->isAutoRepeat()) {
                callback_();
                return true;
            }
        }
        return QObject::eventFilter(obj, event);
    }

  private:
    void (*callback_)();
};

} // namespace

extern "C" void omniprog_qt_watch_enter(void *widget, void (*callback)()) {
    auto *edit = static_cast<QLineEdit *>(widget);
    if (!edit || !callback)
        return;
    // One filter per edit box; a repeated call replaces the callback object.
    for (QObject *child : edit->children()) {
        if (auto *existing = dynamic_cast<SearchEnterFilter *>(child)) {
            edit->removeEventFilter(existing);
            delete existing;
        }
    }
    edit->installEventFilter(new SearchEnterFilter(edit, callback));
}
