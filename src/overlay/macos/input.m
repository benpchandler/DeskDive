#import <AppKit/AppKit.h>
#import <objc/message.h>
#include <stdbool.h>

// All calls (including asynchronous input-method callbacks) run on the main
// thread. The receiver copies the bytes and updates the document synchronously.
enum { DDMark = 1, DDInsert, DDUnmark, DDCancel, DDDelete, DDEnter, DDToggleLauncher };
typedef void (*DDInput)(const void *, NSWindow *, unsigned, const char *, NSUInteger, NSRange, NSRange);
static const NSRange unspecified = {NSNotFound, 0};

@interface DeskDiveInputView : NSView <NSTextInputClient> {
@public
    const void *context;
    DDInput send;
    BOOL active;
    NSString *document;
    NSRange marked, selection;
    NSRect candidate;
    BOOL handlingKey, consumed;
    NSVisualEffectView *backdrop;
}
@end

@implementation DeskDiveInputView
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)hasMarkedText { return marked.length != 0; }
- (NSRange)markedRange { return marked; }
- (NSRange)selectedRange { return selection; }
- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText { return @[]; }
- (NSInteger)windowLevel { return self.window.level; }

- (void)emit:(unsigned)kind text:(id)value selected:(NSRange)range replacing:(NSRange)replacement {
    if (!active || !send) return;
    NSString *text = [value isKindOfClass:NSAttributedString.class] ? [value string] : value;
    const char *bytes = text.UTF8String;
    if (!bytes) return;
    if (handlingKey) consumed = YES;
    send(context, self.window, kind, bytes, [text lengthOfBytesUsingEncoding:NSUTF8StringEncoding],
         range, replacement);
}

- (void)setMarkedText:(id)value selectedRange:(NSRange)range replacementRange:(NSRange)replacement {
    [self emit:DDMark text:value selected:range replacing:replacement];
}

- (void)insertText:(id)value replacementRange:(NSRange)range {
    [self emit:DDInsert text:value selected:unspecified replacing:range];
}

- (void)unmarkText {
    if (self.hasMarkedText) [self emit:DDUnmark text:@"" selected:unspecified replacing:unspecified];
}

- (void)cancelOperation:(id)sender {
    BOOL composing = self.hasMarkedText;
    [self emit:DDCancel text:@"" selected:unspecified replacing:unspecified];
    if (composing) [self.inputContext discardMarkedText];
}

- (void)keyDown:(NSEvent *)event {
    // Option+Space toggles or focuses the DeskDive Launcher / Idle pill.
    if (event.keyCode == 49 && (event.modifierFlags & NSEventModifierFlagOption) != 0) {
        if (send) {
            send(context, self.window, DDToggleLauncher, "", 0, unspecified, unspecified);
        }
        return;
    }
    if (!active) return;
    // Escape discards instead of accepting via unmarkText. The physical
    // interruption monitor receives the Quartz event independently.
    if (event.keyCode == 53 && self.hasMarkedText) {
        [self cancelOperation:self];
        return;
    }
    handlingKey = YES;
    consumed = self.hasMarkedText;
    [self interpretKeyEvents:@[event]];
    handlingKey = NO;
}

- (void)doCommandBySelector:(SEL)command {
    if (!active || (handlingKey && consumed)) return;
    if (command == @selector(cancelOperation:)) {
        [self cancelOperation:self];
    } else if (command == @selector(deleteBackward:)) {
        [self emit:DDDelete text:@"" selected:unspecified replacing:unspecified];
    } else if (command == @selector(insertNewline:)) {
        [self emit:DDEnter text:@"" selected:unspecified replacing:unspecified];
    } else {
        [super doCommandBySelector:command];
    }
}

- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)range
                                                actualRange:(NSRangePointer)actual {
    if (actual) *actual = unspecified;
    if (range.location > document.length || range.length > document.length - range.location)
        return nil;
    NSUInteger end = NSMaxRange(range);
    if ((range.location < document.length && CFStringIsSurrogateLowCharacter([document characterAtIndex:range.location])) ||
        (end < document.length && CFStringIsSurrogateLowCharacter([document characterAtIndex:end])))
        return nil;
    if (actual) *actual = range;
    return [[NSAttributedString alloc] initWithString:[document substringWithRange:range]];
}

- (NSRect)firstRectForCharacterRange:(NSRange)range actualRange:(NSRangePointer)actual {
    // The single-line HUD reports its visible selection, or its insertion
    // edge for a caret query. Window coordinates are already in points.
    NSRect local = candidate;
    NSRange covered = selection;
    if (!range.length) {
        local.origin.x += local.size.width;
        local.size.width = 0;
        covered = NSMakeRange(NSMaxRange(selection), 0);
    }
    if (actual) *actual = covered;
    NSWindow *window = self.window;
    if (!window || !active) return NSZeroRect;
    SEL convert = @selector(convertRectToScreen:);
#if defined(__x86_64__)
    NSRect result;
    ((void (*)(NSRect *, id, SEL, NSRect))objc_msgSend_stret)(&result, window, convert, local);
    return result;
#else
    return ((NSRect (*)(id, SEL, NSRect))objc_msgSend)(window, convert, local);
#endif
}

- (NSUInteger)characterIndexForPoint:(NSPoint)point {
    NSRect box = [self firstRectForCharacterRange:selection actualRange:NULL];
    return NSPointInRect(point, NSInsetRect(box, -1, 0)) ? selection.location : NSNotFound;
}
@end

void deskdive_input_install(NSWindow *window, const void *context, DDInput send) {
    DeskDiveInputView *view = [[DeskDiveInputView alloc] initWithFrame:window.contentView.bounds];
    view->context = context;
    view->send = send;
    view->document = @"";
    view->marked = unspecified;
    view->backdrop = nil;
    window.contentView = view;
}

void deskdive_panel_apply_vibrancy(NSWindow *window, double corner_radius, NSView *content) {
    DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
    if (!view) return;
    view.wantsLayer = YES;
    if (view.layer) {
        view.layer.cornerRadius = corner_radius;
        view.layer.masksToBounds = YES;
        view.layer.borderWidth = 1.0;
        view.layer.borderColor = [[NSColor colorWithCalibratedWhite:0.0 alpha:0.08] CGColor];
    }
    if (!view->backdrop) {
        NSVisualEffectView *fx = [[NSVisualEffectView alloc] initWithFrame:view.bounds];
        fx.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
        fx.material = NSVisualEffectMaterialPopover;
        fx.blendingMode = NSVisualEffectBlendingModeBehindWindow;
        fx.state = NSVisualEffectStateActive;
        fx.appearance = [NSAppearance appearanceNamed:NSAppearanceNameAqua];
        view->backdrop = fx;
    }
    view->backdrop.frame = view.bounds;
    if (content) {
        view.subviews = @[view->backdrop, content];
    } else {
        view.subviews = @[view->backdrop];
    }
}

void deskdive_input_sync(NSWindow *window, const char *bytes, NSUInteger length,
                         NSRange marked, NSRange selection) {
    DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
    view->document = [[NSString alloc] initWithBytes:bytes length:length encoding:NSUTF8StringEncoding];
    view->marked = marked;
    view->selection = selection;
}

void deskdive_input_anchor(NSWindow *window, NSRect local) {
    DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
    view->candidate = local;
    if (view->active) [view.inputContext invalidateCharacterCoordinates];
}

bool deskdive_input_focus(NSWindow *window, bool editing, bool discard) {
    DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
    view->active = editing;
    if (!editing && discard) {
        view->document = @"";
        view->marked = unspecified;
        view->selection = NSMakeRange(0, 0);
        [view.inputContext discardMarkedText];
    }
    if (![window makeFirstResponder:editing ? view : nil]) return false;
    if (editing) [view.inputContext invalidateCharacterCoordinates];
    return true;
}

typedef void (*DDPanelDismissCallback)(void);
static id gPanelGlobalMonitor = nil;
static id gPanelLocalMonitor = nil;
static DDPanelDismissCallback gPanelDismissCb = NULL;
static __weak NSWindow *gTrackedPanelWindow = nil;
static __weak NSWindow *gTrackedPillWindow = nil;

static void dd_fire_panel_dismiss(void) {
    DDPanelDismissCallback cb = gPanelDismissCb;
    if (cb) {
        cb();
    }
}

static BOOL dd_point_in_window(NSPoint screenPt, NSWindow *win) {
    if (!win || !win.isVisible) return NO;
    return NSPointInRect(screenPt, win.frame);
}

// Install or tear down lightweight global + local event monitors while the Quick Panel
// popover is open so clicking anywhere outside it or pressing Escape dismisses it cleanly.
void deskdive_panel_dismiss_monitor_set(
    bool active,
    NSWindow *panel_win,
    NSWindow *pill_win,
    DDPanelDismissCallback cb
) {
    if (!active) {
        if (gPanelGlobalMonitor) {
            [NSEvent removeMonitor:gPanelGlobalMonitor];
            gPanelGlobalMonitor = nil;
        }
        if (gPanelLocalMonitor) {
            [NSEvent removeMonitor:gPanelLocalMonitor];
            gPanelLocalMonitor = nil;
        }
        gPanelDismissCb = NULL;
        gTrackedPanelWindow = nil;
        gTrackedPillWindow = nil;
        return;
    }

    gTrackedPanelWindow = panel_win;
    gTrackedPillWindow = pill_win;
    gPanelDismissCb = cb;
    if (gPanelGlobalMonitor || gPanelLocalMonitor) {
        return;
    }

    NSEventMask globalMask =
        NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown | NSEventMaskKeyDown;
    gPanelGlobalMonitor = [NSEvent addGlobalMonitorForEventsMatchingMask:globalMask
                                                                 handler:^(NSEvent *event) {
        if (event.type == NSEventTypeKeyDown) {
            if (event.keyCode == 53) {
                dd_fire_panel_dismiss();
            }
            return;
        }
        NSPoint loc = [NSEvent mouseLocation];
        if (!dd_point_in_window(loc, gTrackedPanelWindow) &&
            !dd_point_in_window(loc, gTrackedPillWindow)) {
            dd_fire_panel_dismiss();
        }
    }];

    gPanelLocalMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown
                                                               handler:^NSEvent *(NSEvent *event) {
        if (event.keyCode == 53) {
            dd_fire_panel_dismiss();
            return nil;
        }
        return event;
    }];
}
