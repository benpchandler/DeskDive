#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#include <libproc.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

static _Atomic uint32_t gBubblesWindowID = 0;

uint32_t deskdive_bubbles_active_window_id(void) {
    return atomic_load_explicit(&gBubblesWindowID, memory_order_acquire);
}

typedef void (*DDBubbleDismissCallback)(const char *id_utf8);
typedef void (*DDBubbleReplyCallback)(const char *id_utf8, const char *text_utf8);

static DDBubbleDismissCallback gDismissCallback = NULL;
static DDBubbleReplyCallback gReplyCallback = NULL;

void deskdive_bubbles_set_dismiss_cb(DDBubbleDismissCallback cb) {
    gDismissCallback = cb;
}

void deskdive_bubbles_set_reply_cb(DDBubbleReplyCallback cb) {
    gReplyCallback = cb;
}

// Walk the parent-PID chain to find the nearest regular GUI NSRunningApplication
// (e.g. Antigravity, Codex, WezTerm, Cursor, Claude) for zero-config idle-bubble focus.
bool deskdive_resolve_parent_gui_app(
    int32_t start_pid,
    uint32_t *out_pid,
    char *out_name,
    size_t out_name_cap
) {
    if (start_pid <= 1 || !out_pid || !out_name || out_name_cap == 0) {
        return false;
    }
    @autoreleasepool {
        pid_t cur = (pid_t)start_pid;
        for (int depth = 0; depth < 16 && cur > 1; ++depth) {
            struct proc_bsdinfo info;
            int ret = proc_pidinfo(cur, PROC_PIDTBSDINFO, 0, &info, (int)sizeof(info));
            if (ret <= 0) {
                break;
            }
            pid_t parent = (pid_t)info.pbi_ppid;
            if (parent <= 1 || parent == cur) {
                break;
            }
            NSRunningApplication *app =
                [NSRunningApplication runningApplicationWithProcessIdentifier:parent];
            if (app && app.activationPolicy == NSApplicationActivationPolicyRegular) {
                NSString *name = app.localizedName;
                if (name && name.length > 0) {
                    const char *utf8 = [name UTF8String];
                    if (utf8 && utf8[0] != '\0') {
                        *out_pid = (uint32_t)parent;
                        strlcpy(out_name, utf8, out_name_cap);
                        return true;
                    }
                }
            }
            cur = parent;
        }
    }
    return false;
}

@interface DeskDiveBubblePanel : NSPanel
@end

@implementation DeskDiveBubblePanel
// Allow becoming key ONLY when the user explicitly clicks a reply field inside this
// NSWindowStyleMaskNonactivatingPanel; orderFrontRegardless never steals focus.
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return NO; }
@end

@interface DeskDiveBubbleDismissButton : NSButton
@property(copy) NSString *bubbleId;
@end

@implementation DeskDiveBubbleDismissButton
@end

@interface DeskDiveBubbleFocusButton : NSButton
@property(assign) pid_t targetPid;
@property(copy) NSString *replyText;
@end

@implementation DeskDiveBubbleFocusButton
@end

@interface DeskDiveBubbleReplyField : NSTextField
@property(copy) NSString *bubbleId;
@property(copy) NSString *bubbleStatus;
@end

@implementation DeskDiveBubbleReplyField
@end

@interface DeskDiveBubbleSendButton : NSButton
@property(copy) NSString *bubbleId;
@end

@implementation DeskDiveBubbleSendButton
@end

@interface DeskDiveBubblesController : NSObject <NSTextFieldDelegate> {
@public
    DeskDiveBubblePanel *panel;
    NSView *container;
    NSMutableArray<NSDictionary *> *items;
    NSMutableDictionary<NSString *, NSString *> *drafts;
    NSMutableDictionary<NSString *, DeskDiveBubbleReplyField *> *replyFields;
}
@end

static NSColor *dd_tone_color(NSString *tone) {
    if ([tone isEqualToString:@"attention"]) {
        return [NSColor colorWithSRGBRed:0.96 green:0.62 blue:0.04 alpha:1.0];
    }
    if ([tone isEqualToString:@"urgent"]) {
        return [NSColor colorWithSRGBRed:0.94 green:0.27 blue:0.27 alpha:1.0];
    }
    return [NSColor colorWithSRGBRed:0.06 green:0.73 blue:0.51 alpha:1.0];
}

// Brighter high-contrast title tint that stays vibrant and legible on the deep charcoal card.
static NSColor *dd_tone_title_color(NSString *tone) {
    if ([tone isEqualToString:@"attention"]) {
        return [NSColor colorWithSRGBRed:1.00 green:0.84 blue:0.32 alpha:1.0];
    }
    if ([tone isEqualToString:@"urgent"]) {
        return [NSColor colorWithSRGBRed:1.00 green:0.62 blue:0.62 alpha:1.0];
    }
    return [NSColor colorWithSRGBRed:0.30 green:0.92 blue:0.68 alpha:1.0];
}

static NSString *dd_status_label(NSString *status) {
    if ([status isEqualToString:@"waiting"]) return @"Waiting";
    if ([status isEqualToString:@"idle"]) return @"Idle";
    return @"Active";
}

static NSColor *dd_status_color(NSString *status) {
    if ([status isEqualToString:@"waiting"]) {
        return [NSColor colorWithSRGBRed:0.22 green:0.94 blue:0.66 alpha:1.0];
    }
    if ([status isEqualToString:@"idle"]) {
        return [NSColor colorWithSRGBRed:0.64 green:0.69 blue:0.78 alpha:0.92];
    }
    return [NSColor colorWithSRGBRed:0.42 green:0.86 blue:0.70 alpha:0.92];
}

@implementation DeskDiveBubblesController

- (instancetype)init {
    self = [super init];
    if (!self) return nil;
    items = [NSMutableArray array];
    drafts = [NSMutableDictionary dictionary];
    replyFields = [NSMutableDictionary dictionary];
    return self;
}

- (void)ensurePanel {
    if (panel) return;
    NSRect frame = NSMakeRect(0, 0, 380, 120);
    NSWindowStyleMask mask =
        NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel;
    panel = [[DeskDiveBubblePanel alloc] initWithContentRect:frame
                                                   styleMask:mask
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
    panel.opaque = NO;
    panel.backgroundColor = [NSColor clearColor];
    panel.hasShadow = NO;
    panel.hidesOnDeactivate = NO;
    panel.becomesKeyOnlyIfNeeded = YES;
    panel.movableByWindowBackground = NO;
    panel.level = NSStatusWindowLevel;
    panel.collectionBehavior =
        NSWindowCollectionBehaviorCanJoinAllSpaces
        | NSWindowCollectionBehaviorStationary
        | NSWindowCollectionBehaviorFullScreenAuxiliary;
    // Allow user Cmd+Shift+4 screenshots; DeskDive's own ScreenCaptureKit capture still
    // excludes this panel cleanly via deskdive_bubbles_active_window_id().
    panel.sharingType = NSWindowSharingReadOnly;
    panel.releasedWhenClosed = NO;

    container = [[NSView alloc] initWithFrame:frame];
    container.wantsLayer = YES;
    container.layer.backgroundColor = [[NSColor clearColor] CGColor];
    panel.contentView = container;
}

- (void)rebuildLayout {
    if (!items || items.count == 0) {
        [replyFields removeAllObjects];
        [self hidePanel];
        return;
    }
    [self ensurePanel];

    // Preserve active editing field + caret so another agent pushing a concurrent bubble
    // never interrupts the user mid-sentence.
    NSString *editingBubbleId = nil;
    NSRange editingRange = NSMakeRange(NSNotFound, 0);
    if (panel && [panel.firstResponder isKindOfClass:[NSTextView class]]) {
        NSTextView *editor = (NSTextView *)panel.firstResponder;
        if ([editor.delegate isKindOfClass:[DeskDiveBubbleReplyField class]]) {
            DeskDiveBubbleReplyField *activeField = (DeskDiveBubbleReplyField *)editor.delegate;
            if (activeField.bubbleId.length > 0) {
                editingBubbleId = [activeField.bubbleId copy];
                drafts[editingBubbleId] = [editor.string copy] ?: @"";
                editingRange = editor.selectedRange;
            }
        }
    }

    for (NSView *sub in [container.subviews copy]) {
        [sub removeFromSuperview];
    }
    [replyFields removeAllObjects];

    const CGFloat cardW = 376.0;
    const CGFloat gap = 10.0;
    const CGFloat headerH = (items.count > 1) ? 24.0 : 0.0;
    const CGFloat padX = 16.0;
    const CGFloat rightPad = 14.0;
    const CGFloat textW = cardW - padX - 36.0;
    const CGFloat replyRowH = 28.0;

    NSMutableArray<NSNumber *> *heights = [NSMutableArray arrayWithCapacity:items.count];
    CGFloat totalH = headerH;
    if (headerH > 0) totalH += 6.0;

    NSFont *titleFont = [NSFont systemFontOfSize:12.5 weight:NSFontWeightSemibold];
    NSFont *agentFont = [NSFont systemFontOfSize:10.5 weight:NSFontWeightMedium];
    NSFont *bodyFont = [NSFont systemFontOfSize:13.0 weight:NSFontWeightRegular];
    NSFont *repliedFont = [NSFont systemFontOfSize:11.0 weight:NSFontWeightRegular];

    for (NSDictionary *item in items) {
        NSString *title = [item[@"title"] isKindOfClass:[NSString class]] ? item[@"title"] : nil;
        NSString *agentLabel = [item[@"agent_label"] isKindOfClass:[NSString class]] ? item[@"agent_label"] : nil;
        NSString *body = [item[@"body"] isKindOfClass:[NSString class]] ? item[@"body"] : @"";
        NSString *lastReply = [item[@"last_reply"] isKindOfClass:[NSString class]] ? item[@"last_reply"] : nil;
        NSString *status = [item[@"status"] isKindOfClass:[NSString class]] ? item[@"status"] : @"active";
        NSString *parentAppName = [item[@"parent_app_name"] isKindOfClass:[NSString class]] ? item[@"parent_app_name"] : nil;
        BOOL showOpenApp = ([status isEqualToString:@"idle"] && lastReply.length > 0 && parentAppName.length > 0);

        CGRect bodyBounds = [body boundingRectWithSize:NSMakeSize(textW, 220.0)
                                               options:(NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingUsesFontLeading)
                                            attributes:@{NSFontAttributeName: bodyFont}
                                               context:nil];
        CGFloat bodyH = ceil(bodyBounds.size.height) + 4.0;
        CGFloat h = 12.0 + 18.0 + 4.0 + bodyH + 10.0 + replyRowH + 10.0;
        if (title.length > 0 && agentLabel.length > 0) {
            h += 16.0;
        }
        if (lastReply.length > 0) {
            h += showOpenApp ? 26.0 : 18.0;
        }
        if (h < 94.0) h = 94.0;
        [heights addObject:@(h)];
        totalH += h;
    }
    totalH += gap * (CGFloat)(items.count > 0 ? items.count - 1 : 0) + 12.0;

    NSRect screenFrame = NSScreen.mainScreen ? NSScreen.mainScreen.visibleFrame
                                             : NSMakeRect(0, 0, 1440, 900);
    CGFloat originX = NSMaxX(screenFrame) - cardW - 22.0;
    CGFloat originY = NSMaxY(screenFrame) - totalH - 18.0;
    if (originY < NSMinY(screenFrame) + 16.0) {
        originY = NSMinY(screenFrame) + 16.0;
    }
    [panel setFrame:NSMakeRect(originX, originY, cardW, totalH) display:NO];
    container.frame = NSMakeRect(0, 0, cardW, totalH);

    CGFloat cursorY = totalH - 6.0;

    if (items.count > 1) {
        cursorY -= headerH;
        DeskDiveBubbleDismissButton *clearAll =
            [DeskDiveBubbleDismissButton buttonWithTitle:@"Dismiss all"
                                                  target:self
                                                  action:@selector(onDismissAll:)];
        clearAll.bezelStyle = NSBezelStyleInline;
        clearAll.bordered = NO;
        clearAll.font = [NSFont systemFontOfSize:11.0 weight:NSFontWeightMedium];
        clearAll.contentTintColor = [NSColor colorWithCalibratedWhite:0.96 alpha:0.96];
        clearAll.wantsLayer = YES;
        clearAll.layer.backgroundColor =
            [[NSColor colorWithSRGBRed:0.07 green:0.08 blue:0.11 alpha:0.92] CGColor];
        clearAll.layer.borderWidth = 1.0;
        clearAll.layer.borderColor = [[NSColor colorWithCalibratedWhite:1.0 alpha:0.14] CGColor];
        clearAll.layer.cornerRadius = 9.0;
        clearAll.frame = NSMakeRect(cardW - 84.0, cursorY + 2.0, 84.0, 20.0);
        [container addSubview:clearAll];
        cursorY -= 6.0;
    }

    for (NSUInteger i = 0; i < items.count; ++i) {
        NSDictionary *item = items[i];
        CGFloat h = [heights[i] doubleValue];
        cursorY -= h;

        NSString *bid = [item[@"id"] isKindOfClass:[NSString class]] ? item[@"id"] : @"";
        NSString *title = [item[@"title"] isKindOfClass:[NSString class]] ? item[@"title"] : nil;
        NSString *agentLabel = [item[@"agent_label"] isKindOfClass:[NSString class]] ? item[@"agent_label"] : nil;
        NSString *body = [item[@"body"] isKindOfClass:[NSString class]] ? item[@"body"] : @"";
        NSString *tone = [item[@"tone"] isKindOfClass:[NSString class]] ? item[@"tone"] : @"info";
        NSString *status = [item[@"status"] isKindOfClass:[NSString class]] ? item[@"status"] : @"active";
        NSString *lastReply = [item[@"last_reply"] isKindOfClass:[NSString class]] ? item[@"last_reply"] : nil;
        NSString *parentAppName = [item[@"parent_app_name"] isKindOfClass:[NSString class]] ? item[@"parent_app_name"] : nil;
        pid_t parentAppPid = [item[@"parent_app_pid"] isKindOfClass:[NSNumber class]]
            ? (pid_t)[item[@"parent_app_pid"] intValue]
            : 0;

        NSColor *accent = dd_tone_color(tone);
        NSColor *titleColor = dd_tone_title_color(tone);
        NSColor *statusColor = dd_status_color(status);
        NSString *statusText = dd_status_label(status);

        NSVisualEffectView *card = [[NSVisualEffectView alloc] initWithFrame:NSMakeRect(0, cursorY, cardW, h)];
        card.material = NSVisualEffectMaterialHUDWindow;
        card.blendingMode = NSVisualEffectBlendingModeBehindWindow;
        card.state = NSVisualEffectStateActive;
        card.appearance = [NSAppearance appearanceNamed:NSAppearanceNameVibrantDark];
        card.wantsLayer = YES;
        card.layer.cornerRadius = 14.0;
        card.layer.masksToBounds = YES;
        card.layer.borderWidth = 1.25;
        card.layer.borderColor = [[accent colorWithAlphaComponent:0.74] CGColor];
        [container addSubview:card];

        // Deep charcoal scrim guarantees crisp >10:1 legibility for vibrant titles & inputs.
        NSView *scrim = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, cardW, h)];
        scrim.wantsLayer = YES;
        scrim.layer.backgroundColor =
            [[NSColor colorWithSRGBRed:0.07 green:0.08 blue:0.11 alpha:0.90] CGColor];
        [card addSubview:scrim];

        NSView *stripe = [[NSView alloc] initWithFrame:NSMakeRect(0, 8.0, 4.0, h - 16.0)];
        stripe.wantsLayer = YES;
        stripe.layer.backgroundColor = [accent CGColor];
        stripe.layer.cornerRadius = 2.0;
        [card addSubview:stripe];

        // Top row: header text + live status pill + close button
        CGFloat topY = h - 10.0;
        CGFloat statusW = 54.0;
        CGFloat closeX = cardW - 28.0;
        CGFloat statusX = closeX - statusW - 4.0;
        CGFloat headerTextW = MAX(80.0, statusX - padX - 8.0);

        NSString *primaryHeader = (title.length > 0)
            ? title
            : (agentLabel.length > 0 ? agentLabel : @"DeskDive");
        NSTextField *tField = [NSTextField labelWithString:primaryHeader];
        tField.font = titleFont;
        tField.textColor = titleColor;
        tField.lineBreakMode = NSLineBreakByTruncatingTail;
        tField.frame = NSMakeRect(padX, topY - 17.0, headerTextW, 17.0);
        [card addSubview:tField];

        // Compact status badge pill
        NSView *statusPill = [[NSView alloc] initWithFrame:NSMakeRect(statusX, topY - 17.0, statusW, 16.0)];
        statusPill.wantsLayer = YES;
        statusPill.layer.cornerRadius = 8.0;
        statusPill.layer.backgroundColor = [[statusColor colorWithAlphaComponent:0.16] CGColor];
        statusPill.layer.borderWidth = 0.75;
        statusPill.layer.borderColor = [[statusColor colorWithAlphaComponent:0.42] CGColor];
        [card addSubview:statusPill];

        NSTextField *statusLabel = [NSTextField labelWithString:statusText];
        statusLabel.font = [NSFont systemFontOfSize:9.5 weight:NSFontWeightSemibold];
        statusLabel.textColor = statusColor;
        statusLabel.alignment = NSTextAlignmentCenter;
        statusLabel.frame = NSMakeRect(2.0, 1.0, statusW - 4.0, 13.0);
        [statusPill addSubview:statusLabel];

        DeskDiveBubbleDismissButton *closeBtn =
            [DeskDiveBubbleDismissButton buttonWithTitle:@"×"
                                                  target:self
                                                  action:@selector(onDismissOne:)];
        closeBtn.bubbleId = bid;
        closeBtn.bordered = NO;
        closeBtn.font = [NSFont systemFontOfSize:15.0 weight:NSFontWeightMedium];
        closeBtn.contentTintColor = [NSColor colorWithCalibratedWhite:0.78 alpha:0.95];
        closeBtn.frame = NSMakeRect(closeX, topY - 19.0, 22.0, 22.0);
        [card addSubview:closeBtn];

        CGFloat bodyTop = topY - 21.0;
        if (title.length > 0 && agentLabel.length > 0) {
            NSTextField *aField = [NSTextField labelWithString:agentLabel];
            aField.font = agentFont;
            aField.textColor = [NSColor colorWithSRGBRed:0.72 green:0.76 blue:0.84 alpha:0.92];
            aField.lineBreakMode = NSLineBreakByTruncatingTail;
            aField.frame = NSMakeRect(padX, bodyTop - 13.0, textW, 13.0);
            [card addSubview:aField];
            bodyTop -= 16.0;
        }

        // Bottom reply bar (present on EVERY bubble)
        CGFloat replyY = 10.0;
        CGFloat sendW = 28.0;
        CGFloat replyBoxW = cardW - padX - rightPad;
        NSView *replyWrap = [[NSView alloc] initWithFrame:NSMakeRect(padX, replyY, replyBoxW, replyRowH)];
        replyWrap.wantsLayer = YES;
        replyWrap.layer.cornerRadius = 8.0;
        replyWrap.layer.backgroundColor = [[NSColor colorWithCalibratedWhite:1.0 alpha:0.08] CGColor];
        replyWrap.layer.borderWidth = 1.0;
        replyWrap.layer.borderColor = [([status isEqualToString:@"waiting"]
            ? [accent colorWithAlphaComponent:0.55]
            : [NSColor colorWithCalibratedWhite:1.0 alpha:0.16]) CGColor];
        [card addSubview:replyWrap];

        DeskDiveBubbleReplyField *replyField =
            [[DeskDiveBubbleReplyField alloc] initWithFrame:NSMakeRect(8.0, 4.0, replyBoxW - sendW - 14.0, 20.0)];
        replyField.bubbleId = bid;
        replyField.bubbleStatus = status;
        replyField.delegate = self;
        replyField.bordered = NO;
        replyField.drawsBackground = NO;
        replyField.focusRingType = NSFocusRingTypeNone;
        replyField.font = [NSFont systemFontOfSize:12.0 weight:NSFontWeightRegular];
        replyField.textColor = [NSColor colorWithCalibratedWhite:0.97 alpha:1.0];
        replyField.usesSingleLineMode = YES;
        replyField.cell.scrollable = YES;
        replyField.cell.wraps = NO;
        NSString *placeholder = [status isEqualToString:@"waiting"]
            ? @"Reply (agent waiting)…"
            : ([status isEqualToString:@"idle"] ? @"Reply (queues & copies)…" : @"Reply…");
        replyField.placeholderAttributedString = [[NSAttributedString alloc]
            initWithString:placeholder
                attributes:@{
                    NSForegroundColorAttributeName: [NSColor colorWithCalibratedWhite:0.65 alpha:0.85],
                    NSFontAttributeName: [NSFont systemFontOfSize:12.0 weight:NSFontWeightRegular],
                }];
        NSString *savedDraft = drafts[bid];
        if (savedDraft.length > 0) {
            replyField.stringValue = savedDraft;
        }
        [replyWrap addSubview:replyField];
        if (bid.length > 0) {
            replyFields[bid] = replyField;
        }

        DeskDiveBubbleSendButton *sendBtn =
            [DeskDiveBubbleSendButton buttonWithTitle:@"↵"
                                               target:self
                                               action:@selector(onSendButton:)];
        sendBtn.bubbleId = bid;
        sendBtn.bordered = NO;
        sendBtn.font = [NSFont systemFontOfSize:13.0 weight:NSFontWeightSemibold];
        sendBtn.contentTintColor = titleColor;
        sendBtn.wantsLayer = YES;
        sendBtn.layer.cornerRadius = 6.0;
        sendBtn.layer.backgroundColor = [[accent colorWithAlphaComponent:0.20] CGColor];
        sendBtn.frame = NSMakeRect(replyBoxW - sendW - 3.0, 3.0, sendW, replyRowH - 6.0);
        [replyWrap addSubview:sendBtn];

        // Optional confirmation + idle "Open <App>" fallback row above reply bar
        CGFloat bodyBottom = replyY + replyRowH + 8.0;
        if (lastReply.length > 0) {
            BOOL showOpenApp = ([status isEqualToString:@"idle"] && parentAppPid > 0 && parentAppName.length > 0);
            CGFloat rowH = showOpenApp ? 22.0 : 15.0;
            CGFloat openBtnW = showOpenApp ? 116.0 : 0.0;
            NSTextField *rField = [NSTextField labelWithString:[NSString stringWithFormat:@"↳ Replied: %@", lastReply]];
            rField.font = repliedFont;
            rField.textColor = [NSColor colorWithSRGBRed:0.64 green:0.90 blue:0.78 alpha:0.92];
            rField.lineBreakMode = NSLineBreakByTruncatingTail;
            rField.frame = NSMakeRect(padX, bodyBottom + (showOpenApp ? 3.0 : 0.0), replyBoxW - openBtnW - 6.0, 15.0);
            [card addSubview:rField];

            if (showOpenApp) {
                NSString *btnTitle = [NSString stringWithFormat:@"Open %@", parentAppName];
                DeskDiveBubbleFocusButton *focusBtn =
                    [DeskDiveBubbleFocusButton buttonWithTitle:btnTitle
                                                        target:self
                                                        action:@selector(onFocusParentApp:)];
                focusBtn.targetPid = parentAppPid;
                focusBtn.replyText = lastReply;
                focusBtn.bordered = NO;
                focusBtn.font = [NSFont systemFontOfSize:10.5 weight:NSFontWeightSemibold];
                focusBtn.contentTintColor = [NSColor colorWithCalibratedWhite:0.96 alpha:1.0];
                focusBtn.wantsLayer = YES;
                focusBtn.layer.cornerRadius = 6.0;
                focusBtn.layer.backgroundColor = [[accent colorWithAlphaComponent:0.28] CGColor];
                focusBtn.layer.borderWidth = 0.75;
                focusBtn.layer.borderColor = [[accent colorWithAlphaComponent:0.60] CGColor];
                focusBtn.frame = NSMakeRect(padX + replyBoxW - openBtnW, bodyBottom, openBtnW, 20.0);
                [card addSubview:focusBtn];
            }
            bodyBottom += rowH + 4.0;
        }

        NSTextField *bField = [NSTextField wrappingLabelWithString:body];
        bField.font = bodyFont;
        bField.textColor = [NSColor colorWithCalibratedWhite:0.96 alpha:1.0];
        bField.maximumNumberOfLines = 0;
        bField.frame = NSMakeRect(padX, bodyBottom, textW, MAX(18.0, bodyTop - bodyBottom));
        [card addSubview:bField];

        cursorY -= gap;
    }

    [panel orderFrontRegardless];
    atomic_store_explicit(&gBubblesWindowID, (uint32_t)panel.windowNumber, memory_order_release);

    if (editingBubbleId.length > 0) {
        DeskDiveBubbleReplyField *restored = replyFields[editingBubbleId];
        if (restored) {
            [panel makeFirstResponder:restored];
            if ([panel.firstResponder isKindOfClass:[NSTextView class]] && editingRange.location != NSNotFound) {
                NSTextView *editor = (NSTextView *)panel.firstResponder;
                NSUInteger len = editor.string.length;
                NSUInteger loc = MIN(editingRange.location, len);
                NSUInteger selLen = MIN(editingRange.length, len - loc);
                [editor setSelectedRange:NSMakeRange(loc, selLen)];
            }
        }
    }
}

- (void)submitReplyForBubbleId:(NSString *)bid {
    if (bid.length == 0) return;
    DeskDiveBubbleReplyField *field = replyFields[bid];
    NSString *raw = field ? field.stringValue : drafts[bid];
    NSString *trimmed = [raw stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
    if (trimmed.length == 0) return;

    // For idle agents, immediately copy the reply to the clipboard so the user can
    // Cmd+V into the parent app if they click "Open <App>".
    if (field && [field.bubbleStatus isEqualToString:@"idle"]) {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        [pb setString:trimmed forType:NSPasteboardTypeString];
    }

    [drafts removeObjectForKey:bid];
    if (field) {
        field.stringValue = @"";
    }
    if (panel) {
        [panel makeFirstResponder:nil];
    }

    if (gReplyCallback) {
        gReplyCallback([bid UTF8String], [trimmed UTF8String]);
    }
}

- (void)controlTextDidChange:(NSNotification *)notification {
    if ([notification.object isKindOfClass:[DeskDiveBubbleReplyField class]]) {
        DeskDiveBubbleReplyField *field = (DeskDiveBubbleReplyField *)notification.object;
        if (field.bubbleId.length > 0) {
            drafts[field.bubbleId] = field.stringValue ?: @"";
        }
    }
}

- (BOOL)control:(NSControl *)control textView:(NSTextView *)textView doCommandBySelector:(SEL)commandSelector {
    (void)textView;
    if (![control isKindOfClass:[DeskDiveBubbleReplyField class]]) {
        return NO;
    }
    DeskDiveBubbleReplyField *field = (DeskDiveBubbleReplyField *)control;
    if (commandSelector == @selector(insertNewline:)) {
        [self submitReplyForBubbleId:field.bubbleId];
        return YES;
    }
    if (commandSelector == @selector(cancelOperation:)) {
        if (panel) {
            [panel makeFirstResponder:nil];
        }
        return YES;
    }
    return NO;
}

- (void)onSendButton:(DeskDiveBubbleSendButton *)sender {
    [self submitReplyForBubbleId:sender.bubbleId];
}

- (void)onFocusParentApp:(DeskDiveBubbleFocusButton *)sender {
    if (sender.replyText.length > 0) {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        [pb setString:sender.replyText forType:NSPasteboardTypeString];
    }
    if (sender.targetPid > 1) {
        NSRunningApplication *app =
            [NSRunningApplication runningApplicationWithProcessIdentifier:sender.targetPid];
        if (app) {
            [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
        }
    }
}

- (void)onDismissOne:(DeskDiveBubbleDismissButton *)sender {
    NSString *bid = sender.bubbleId ?: @"";
    [drafts removeObjectForKey:bid];
    NSPredicate *keep = [NSPredicate predicateWithBlock:^BOOL(NSDictionary *d, NSDictionary *_) {
        NSString *cur = [d[@"id"] isKindOfClass:[NSString class]] ? d[@"id"] : @"";
        return ![cur isEqualToString:bid];
    }];
    [items filterUsingPredicate:keep];
    [self rebuildLayout];
    if (gDismissCallback) {
        gDismissCallback([bid UTF8String]);
    }
}

- (void)onDismissAll:(id)sender {
    (void)sender;
    [items removeAllObjects];
    [drafts removeAllObjects];
    [self hidePanel];
    if (gDismissCallback) {
        gDismissCallback("");
    }
}

- (void)hidePanel {
    if (panel) {
        [panel makeFirstResponder:nil];
        [panel orderOut:nil];
    }
    atomic_store_explicit(&gBubblesWindowID, 0, memory_order_release);
}

@end

static DeskDiveBubblesController *dd_bubbles_controller(void) {
    static DeskDiveBubblesController *shared = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        shared = [[DeskDiveBubblesController alloc] init];
    });
    return shared;
}

static void dd_run_main(dispatch_block_t block) {
    if ([NSThread isMainThread]) {
        block();
    } else {
        dispatch_async(dispatch_get_main_queue(), block);
    }
}

void deskdive_bubbles_sync(const char *bubbles_json_utf8) {
    NSString *jsonStr = bubbles_json_utf8 ? [NSString stringWithUTF8String:bubbles_json_utf8] : @"[]";
    dd_run_main(^{
        NSData *data = [jsonStr dataUsingEncoding:NSUTF8StringEncoding];
        id parsed = data ? [NSJSONSerialization JSONObjectWithData:data options:0 error:nil] : nil;
        DeskDiveBubblesController *ctrl = dd_bubbles_controller();
        [ctrl->items removeAllObjects];
        if ([parsed isKindOfClass:[NSArray class]]) {
            for (id entry in (NSArray *)parsed) {
                if ([entry isKindOfClass:[NSDictionary class]]) {
                    [ctrl->items addObject:entry];
                }
            }
        }
        [ctrl rebuildLayout];
    });
}

void deskdive_bubbles_hide(void) {
    dd_run_main(^{
        DeskDiveBubblesController *ctrl = dd_bubbles_controller();
        [ctrl->items removeAllObjects];
        [ctrl->drafts removeAllObjects];
        [ctrl hidePanel];
    });
}
