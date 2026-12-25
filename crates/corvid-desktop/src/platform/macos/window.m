#import <AppKit/AppKit.h>

void corvid_desktop_drag_window(void *view) {
    __weak NSWindow *target = [(__bridge NSView *)view window];
    NSEvent *event = NSApp.currentEvent;
    if (event.type != NSEventTypeLeftMouseDown || event.window != target) return;

    // Dragging can dispatch resize and move callbacks. Leave GPUI's input update first.
    dispatch_async(dispatch_get_main_queue(), ^{
        NSWindow *window = target;
        if (window.isVisible && (NSEvent.pressedMouseButtons & 1)) {
            [window performWindowDragWithEvent:event];
        }
    });
}

void corvid_desktop_bring_all_to_front(void) {
    [NSApp arrangeInFront:nil];
}

void corvid_desktop_discard_ime_marked_text(void *view) {
    __weak NSView *target = (__bridge NSView *)view;
    dispatch_async(dispatch_get_main_queue(), ^{
        NSView *nsView = target;
        if (!nsView) return;
        NSTextInputContext *context = [nsView inputContext];
        if (context) {
            [context discardMarkedText];
        }
    });
}

void corvid_desktop_configure_macos_menus(void) {
    NSMenu *mainMenu = NSApp.mainMenu;
    if (!mainMenu) return;

    NSMenuItem *helpItem = [mainMenu itemWithTitle:@"Help"];
    if (helpItem.submenu) {
        [NSApp setHelpMenu:helpItem.submenu];
    }

    NSMenuItem *viewItem = [mainMenu itemWithTitle:@"View"];
    if (viewItem.submenu) {
        NSMenuItem *fullScreenItem = [viewItem.submenu itemWithTitle:@"Enter Full Screen"];
        if (fullScreenItem) {
            // Routing through AppKit's responder chain suppresses duplicate
            // automatic Full Screen entries and toggles the localized title.
            fullScreenItem.target = nil;
            fullScreenItem.action = @selector(toggleFullScreen:);
        }
    }
}
