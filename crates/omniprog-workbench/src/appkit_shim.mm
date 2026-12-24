// SPDX-License-Identifier: GPL-3.0-or-later
// AppKit helper for the native search box: Winio's Edit wrapper only exposes
// text changes, so a local key monitor restores Enter-to-find while keeping
// the native NSTextField field editor (including IME composition) intact.

#import <AppKit/AppKit.h>

typedef void (*omniprog_enter_callback)(void);

static id g_enter_monitor = nil;

extern "C" void omniprog_appkit_watch_enter(void *view_ptr,
                                             omniprog_enter_callback callback) {
    NSTextField *field = (__bridge NSTextField *)view_ptr;
    if (!field || !callback)
        return;

    if (g_enter_monitor) {
        [NSEvent removeMonitor:g_enter_monitor];
        [g_enter_monitor release];
        g_enter_monitor = nil;
    }

    id monitor = [NSEvent
        addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown
                                     handler:^NSEvent *(NSEvent *event) {
                                       if (event.keyCode == 36 ||
                                           event.keyCode == 76) {
                                           NSWindow *window = field.window;
                                           NSResponder *editor =
                                               [field currentEditor];
                                           if (window && event.window == window &&
                                               editor &&
                                               window.firstResponder == editor) {
                                               BOOL composing = NO;
                                               if ([editor
                                                       isKindOfClass:[NSTextView
                                                                         class]]) {
                                                   composing =
                                                       [(NSTextView *)editor
                                                           hasMarkedText];
                                               }
                                               if (!composing) {
                                                   callback();
                                                   return nil;
                                               }
                                           }
                                       }
                                       return event;
                                     }];
    g_enter_monitor = [monitor retain];
}

extern "C" void omniprog_appkit_style_checkbox(void *view_ptr, bool compact) {
    NSButton *button = (__bridge NSButton *)view_ptr;
    if (!button)
        return;
    const CGFloat size = compact ? 11.0 : [NSFont systemFontSize];
    [button setFont:[NSFont systemFontOfSize:size]];
}

extern "C" void omniprog_appkit_set_window_icon(void *window_ptr,
                                                const unsigned char *data,
                                                int len) {
    (void)window_ptr;
    if (!data || len <= 0)
        return;
    NSData *bytes = [NSData dataWithBytes:data length:(NSUInteger)len];
    NSImage *image = [[NSImage alloc] initWithData:bytes];
    if (!image)
        return;
    [NSApp setApplicationIconImage:image];
    [image release];
}

extern "C" void omniprog_appkit_set_always_on_top(void *window_ptr, bool on) {
    NSWindow *window = (__bridge NSWindow *)window_ptr;
    if (!window)
        return;
    window.level = on ? NSFloatingWindowLevel : NSNormalWindowLevel;
}

extern "C" bool omniprog_appkit_cursor_pos(double *x, double *y) {
    if (!x || !y)
        return false;
    NSPoint point = [NSEvent mouseLocation];
    *x = point.x;
    *y = point.y;
    return true;
}

extern "C" bool omniprog_appkit_left_button_down() {
    return ([NSEvent pressedMouseButtons] & 1UL) != 0;
}

extern "C" bool omniprog_appkit_focus_view(void *view_ptr) {
    NSView *view = (__bridge NSView *)view_ptr;
    if (!view || !view.window)
        return false;
    return [view.window makeFirstResponder:view];
}
