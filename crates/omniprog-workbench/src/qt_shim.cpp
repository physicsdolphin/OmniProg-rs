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

    // Keep a single native Qt style (Fusion) so control shapes are identical
    // across desktops; colours come from the palette below.
    if (auto *fusion = QStyleFactory::create("Fusion"))
        QApplication::setStyle(fusion);

    QFont ui("Noto Sans CJK SC");
    ui.setPointSize(10);
    QApplication::setFont(ui);

    QPalette p;
    if (dark) {
        // Base tokens mirror theme.rs (dark palette).
        p.setColor(QPalette::Window, rgb(32, 32, 32));
        p.setColor(QPalette::WindowText, rgb(235, 235, 235));
        p.setColor(QPalette::Base, rgb(27, 29, 33));
        p.setColor(QPalette::AlternateBase, rgb(43, 43, 43));
        p.setColor(QPalette::ToolTipBase, rgb(43, 46, 53));
        p.setColor(QPalette::ToolTipText, rgb(235, 235, 235));
        p.setColor(QPalette::Text, rgb(235, 235, 235));
        p.setColor(QPalette::Button, rgb(56, 56, 56));
        p.setColor(QPalette::ButtonText, rgb(235, 235, 235));
        p.setColor(QPalette::BrightText, rgb(255, 255, 255));
        p.setColor(QPalette::Link, rgb(122, 167, 255));
        p.setColor(QPalette::LinkVisited, rgb(160, 150, 255));
        p.setColor(QPalette::Highlight, rgb(53, 95, 141));
        p.setColor(QPalette::HighlightedText, rgb(255, 255, 255));
        p.setColor(QPalette::PlaceholderText, rgb(122, 128, 138));
        p.setColor(QPalette::Light, rgb(78, 82, 92));
        p.setColor(QPalette::Midlight, rgb(62, 66, 74));
        p.setColor(QPalette::Mid, rgb(58, 61, 68));
        p.setColor(QPalette::Dark, rgb(43, 46, 53));
        p.setColor(QPalette::Shadow, rgb(18, 19, 22));

        p.setColor(QPalette::Disabled, QPalette::WindowText, rgb(118, 122, 132));
        p.setColor(QPalette::Disabled, QPalette::Text, rgb(118, 122, 132));
        p.setColor(QPalette::Disabled, QPalette::ButtonText, rgb(118, 122, 132));
        p.setColor(QPalette::Disabled, QPalette::Base, rgb(32, 34, 38));
        p.setColor(QPalette::Disabled, QPalette::Button, rgb(43, 45, 50));
        p.setColor(QPalette::Disabled, QPalette::Highlight, rgb(70, 76, 86));
        p.setColor(QPalette::Disabled, QPalette::HighlightedText, rgb(150, 154, 162));
    } else {
        // Base tokens mirror theme.rs (light palette).
        p.setColor(QPalette::Window, rgb(243, 244, 246));
        p.setColor(QPalette::WindowText, rgb(20, 20, 20));
        p.setColor(QPalette::Base, rgb(255, 255, 255));
        p.setColor(QPalette::AlternateBase, rgb(237, 241, 247));
        p.setColor(QPalette::ToolTipBase, rgb(255, 255, 255));
        p.setColor(QPalette::ToolTipText, rgb(20, 20, 20));
        p.setColor(QPalette::Text, rgb(20, 20, 20));
        p.setColor(QPalette::Button, rgb(237, 241, 247));
        p.setColor(QPalette::ButtonText, rgb(20, 20, 20));
        p.setColor(QPalette::BrightText, rgb(255, 255, 255));
        p.setColor(QPalette::Link, rgb(0, 51, 170));
        p.setColor(QPalette::LinkVisited, rgb(80, 40, 130));
        p.setColor(QPalette::Highlight, rgb(0, 103, 192));
        p.setColor(QPalette::HighlightedText, rgb(255, 255, 255));
        p.setColor(QPalette::PlaceholderText, rgb(130, 134, 142));
        p.setColor(QPalette::Light, rgb(255, 255, 255));
        p.setColor(QPalette::Midlight, rgb(245, 247, 250));
        p.setColor(QPalette::Mid, rgb(222, 226, 232));
        p.setColor(QPalette::Dark, rgb(170, 174, 182));
        p.setColor(QPalette::Shadow, rgb(120, 124, 132));

        p.setColor(QPalette::Disabled, QPalette::WindowText, rgb(130, 134, 142));
        p.setColor(QPalette::Disabled, QPalette::Text, rgb(130, 134, 142));
        p.setColor(QPalette::Disabled, QPalette::ButtonText, rgb(130, 134, 142));
        p.setColor(QPalette::Disabled, QPalette::Base, rgb(243, 244, 246));
        p.setColor(QPalette::Disabled, QPalette::Button, rgb(230, 233, 238));
        p.setColor(QPalette::Disabled, QPalette::Highlight, rgb(190, 194, 202));
        p.setColor(QPalette::Disabled, QPalette::HighlightedText, rgb(255, 255, 255));
    }

    QApplication::setPalette(p);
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
    if (!button)
        return;

    if (g_dark) {
        switch (kind) {
        case 1: // accent (Connect)
            button->setStyleSheet(
                "QPushButton {"
                " background-color: #8fc1e8; color: #0d1b26;"
                " border: 1px solid #6fa9d6; border-radius: 5px;"
                " padding: 2px 10px; font-weight: 600; }"
                "QPushButton:hover { background-color: #a5d0f0; }"
                "QPushButton:pressed { background-color: #78acd6; }"
                "QPushButton:disabled { background-color: #34414d; color: #7f8b98;"
                " border-color: #3e4a56; }");
            break;
        case 2: // danger outline (Disconnect)
            button->setStyleSheet(
                "QPushButton {"
                " background-color: #2b2b2b; color: #ff8a7a;"
                " border: 1px solid #7a4038; border-radius: 5px;"
                " padding: 2px 10px; }"
                "QPushButton:hover { background-color: #3a2422; border-color: #c42b1c; }"
                "QPushButton:pressed { background-color: #4a2824; }"
                "QPushButton:disabled { background-color: #2b2b2b; color: #7a5a55;"
                " border-color: #4a3a37; }");
            break;
        case 3: // subtle neutral (Auto Connect / Advanced / language)
            button->setStyleSheet(
                "QPushButton {"
                " background-color: #383838; color: #ebebeb;"
                " border: 1px solid #4a4e57; border-radius: 5px;"
                " padding: 2px 10px; }"
                "QPushButton:hover { background-color: #44464b; border-color: #5a5f6a; }"
                "QPushButton:pressed { background-color: #2f3136; }"
                "QPushButton:disabled { background-color: #2f3136; color: #767a84;"
                " border-color: #3a3d44; }");
            break;
        case 4: // green (Auto Connect)
            button->setStyleSheet(
                "QPushButton {"
                " background-color: #188438; color: #ffffff;"
                " border: 1px solid #1b9040; border-radius: 5px;"
                " padding: 2px 10px; font-weight: 600; }"
                "QPushButton:hover { background-color: #209642; }"
                "QPushButton:pressed { background-color: #106e2c; }"
                "QPushButton:disabled { background-color: #344c3a; color: #aac4b0;"
                " border-color: #3f5a46; }");
            break;
        case 5: // amber outline (Detect Chip)
            button->setStyleSheet(
                "QPushButton {"
                " background-color: #332f23; color: #ffbe66;"
                " border: 1px solid #8a6a2c; border-radius: 5px;"
                " padding: 2px 10px; font-weight: 600; }"
                "QPushButton:hover { background-color: #403a27; border-color: #ffbe66; }"
                "QPushButton:pressed { background-color: #2a271d; }"
                "QPushButton:disabled { background-color: #2f2c25; color: #8a7a5c;"
                " border-color: #4a4130; }");
            break;
        default:
            break;
        }
        return;
    }

    switch (kind) {
    case 1: // accent (Connect)
        button->setStyleSheet(
            "QPushButton {"
            " background-color: #0067c0; color: #ffffff;"
            " border: 1px solid #005aa8; border-radius: 5px;"
            " padding: 2px 10px; font-weight: 600; }"
            "QPushButton:hover { background-color: #1578d3; }"
            "QPushButton:pressed { background-color: #005499; }"
            "QPushButton:disabled { background-color: #cbd6e2; color: #6d7b8c;"
            " border-color: #b8c4d2; }");
        break;
    case 2: // danger outline (Disconnect)
        button->setStyleSheet(
            "QPushButton {"
            " background-color: #faf2f1; color: #a02216;"
            " border: 1px solid #ce9a94; border-radius: 5px;"
            " padding: 2px 10px; }"
            "QPushButton:hover { background-color: #f5d8d4; border-color: #c42b1c; }"
            "QPushButton:pressed { background-color: #efc4bf; }"
            "QPushButton:disabled { background-color: #f0f0f0; color: #96807c;"
            " border-color: #d8c8c5; }");
        break;
    case 3: // subtle neutral (Auto Connect / Advanced / language)
        button->setStyleSheet(
            "QPushButton {"
            " background-color: #edf1f7; color: #141414;"
            " border: 1px solid #b6bac3; border-radius: 5px;"
            " padding: 2px 10px; }"
            "QPushButton:hover { background-color: #e2e8f1; border-color: #9da3ae; }"
            "QPushButton:pressed { background-color: #d5dce7; }"
            "QPushButton:disabled { background-color: #edf0f4; color: #82868e;"
            " border-color: #d0d4db; }");
        break;
    case 4: // green (Auto Connect)
        button->setStyleSheet(
            "QPushButton {"
            " background-color: #107c10; color: #ffffff;"
            " border: 1px solid #0c6c0c; border-radius: 5px;"
            " padding: 2px 10px; font-weight: 600; }"
            "QPushButton:hover { background-color: #188c18; }"
            "QPushButton:pressed { background-color: #0c680c; }"
            "QPushButton:disabled { background-color: #cce4cc; color: #446e44;"
            " border-color: #b4d4b4; }");
        break;
    case 5: // amber outline (Detect Chip)
        button->setStyleSheet(
            "QPushButton {"
            " background-color: #fff4de; color: #9c4e00;"
            " border: 1px solid #deb878; border-radius: 5px;"
            " padding: 2px 10px; font-weight: 600; }"
            "QPushButton:hover { background-color: #ffe9c4; border-color: #9c4e00; }"
            "QPushButton:pressed { background-color: #f7ddb0; }"
            "QPushButton:disabled { background-color: #f5f1e8; color: #a08a68;"
            " border-color: #e0d3bd; }");
        break;
    default:
        break;
    }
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
