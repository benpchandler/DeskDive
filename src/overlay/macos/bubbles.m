#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>

static _Atomic uint32_t gBubblesWindowID = 0;

uint32_t deskdive_bubbles_active_window_id(void) {
    return atomic_load_explicit(&gBubblesWindowID, memory_order_acquire);
}

typedef void (*DDBubbleDismissCallback)(const char *id_utf8);
static DDBubbleDismissCallback gDismissCallback = NULL;

void deskdive_bubbles_set_dismiss_cb(DDBubbleDismissCallback cb) {
    gDismissCallback = cb;
}

@interface DeskDiveBubblePanel : NSPanel
@end

@implementation DeskDiveBubblePanel
- (BOOL)canBecomeKeyWindow { return NO; }
- (BOOL)canBecomeMainWindow { return NO; }
@end

@interface DeskDiveBubbleDismissButton : NSButton
@property(copy) NSString *bubbleId;
@end

@implementation DeskDiveBubbleDismissButton
@end

@interface DeskDiveBubblesController : NSObject {
@public
    DeskDiveBubblePanel *panel;
    NSView *container;
    NSMutableArray<NSDictionary *> *items;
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

@implementation DeskDiveBubblesController

- (instancetype)init {
    self = [super init];
    if (!self) return nil;
    items = [NSMutableArray array];
    return self;
}

- (void)ensurePanel {
    if (panel) return;
    NSRect frame = NSMakeRect(0, 0, 360, 100);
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
        [self hidePanel];
        return;
    }
    [self ensurePanel];
    for (NSView *sub in [container.subviews copy]) {
        [sub removeFromSuperview];
    }

    const CGFloat cardW = 356.0;
    const CGFloat gap = 10.0;
    const CGFloat headerH = (items.count > 1) ? 24.0 : 0.0;
    const CGFloat padX = 16.0;
    const CGFloat textW = cardW - padX - 34.0;

    NSMutableArray<NSNumber *> *heights = [NSMutableArray arrayWithCapacity:items.count];
    CGFloat totalH = headerH;
    if (headerH > 0) totalH += 6.0;

    NSFont *titleFont = [NSFont systemFontOfSize:12.5 weight:NSFontWeightSemibold];
    NSFont *bodyFont = [NSFont systemFontOfSize:13.0 weight:NSFontWeightRegular];

    for (NSDictionary *item in items) {
        NSString *title = [item[@"title"] isKindOfClass:[NSString class]] ? item[@"title"] : nil;
        NSString *body = [item[@"body"] isKindOfClass:[NSString class]] ? item[@"body"] : @"";
        CGRect bodyBounds = [body boundingRectWithSize:NSMakeSize(textW, 240.0)
                                               options:(NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingUsesFontLeading)
                                            attributes:@{NSFontAttributeName: bodyFont}
                                               context:nil];
        CGFloat bodyH = ceil(bodyBounds.size.height) + 4.0;
        CGFloat h = 20.0 + bodyH;
        if (title && title.length > 0) {
            h += 20.0;
        }
        if (h < 54.0) h = 54.0;
        [heights addObject:@(h)];
        totalH += h;
    }
    totalH += gap * (CGFloat)(items.count > 0 ? items.count - 1 : 0) + 12.0;

    NSRect screenFrame = NSScreen.mainScreen ? NSScreen.mainScreen.visibleFrame
                                             : NSMakeRect(0, 0, 1440, 900);
    // Position upper-right below the menu bar and clear of the top-center HUD pill.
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
        NSString *body = [item[@"body"] isKindOfClass:[NSString class]] ? item[@"body"] : @"";
        NSString *tone = [item[@"tone"] isKindOfClass:[NSString class]] ? item[@"tone"] : @"info";
        NSColor *accent = dd_tone_color(tone);
        NSColor *titleColor = dd_tone_title_color(tone);

        NSVisualEffectView *card = [[NSVisualEffectView alloc] initWithFrame:NSMakeRect(0, cursorY, cardW, h)];
        card.material = NSVisualEffectMaterialHUDWindow;
        card.blendingMode = NSVisualEffectBlendingModeBehindWindow;
        card.state = NSVisualEffectStateActive;
        card.appearance = [NSAppearance appearanceNamed:NSAppearanceNameVibrantDark];
        card.wantsLayer = YES;
        card.layer.cornerRadius = 14.0;
        card.layer.masksToBounds = YES;
        card.layer.borderWidth = 1.25;
        card.layer.borderColor = [[accent colorWithAlphaComponent:0.72] CGColor];
        [container addSubview:card];

        // Deep charcoal scrim inside the glass card guarantees crisp contrast (>10:1)
        // for vibrant goldenrod/emerald/coral titles regardless of wallpaper behind it.
        NSView *scrim = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, cardW, h)];
        scrim.wantsLayer = YES;
        scrim.layer.backgroundColor =
            [[NSColor colorWithSRGBRed:0.07 green:0.08 blue:0.11 alpha:0.88] CGColor];
        [card addSubview:scrim];

        NSView *stripe = [[NSView alloc] initWithFrame:NSMakeRect(0, 8.0, 4.0, h - 16.0)];
        stripe.wantsLayer = YES;
        stripe.layer.backgroundColor = [accent CGColor];
        stripe.layer.cornerRadius = 2.0;
        [card addSubview:stripe];

        CGFloat textTop = h - 10.0;
        if (title && title.length > 0) {
            NSTextField *tField = [NSTextField labelWithString:title];
            tField.font = titleFont;
            tField.textColor = titleColor;
            tField.lineBreakMode = NSLineBreakByTruncatingTail;
            tField.frame = NSMakeRect(padX, textTop - 17.0, textW, 17.0);
            [card addSubview:tField];
            textTop -= 20.0;
        }

        NSTextField *bField = [NSTextField wrappingLabelWithString:body];
        bField.font = bodyFont;
        bField.textColor = [NSColor colorWithCalibratedWhite:0.96 alpha:1.0];
        bField.maximumNumberOfLines = 0;
        bField.frame = NSMakeRect(padX, 10.0, textW, MAX(18.0, textTop - 10.0));
        [card addSubview:bField];

        DeskDiveBubbleDismissButton *closeBtn =
            [DeskDiveBubbleDismissButton buttonWithTitle:@"×"
                                                  target:self
                                                  action:@selector(onDismissOne:)];
        closeBtn.bubbleId = bid;
        closeBtn.bordered = NO;
        closeBtn.font = [NSFont systemFontOfSize:15.0 weight:NSFontWeightMedium];
        closeBtn.contentTintColor = [NSColor colorWithCalibratedWhite:0.78 alpha:0.95];
        closeBtn.frame = NSMakeRect(cardW - 30.0, h - 28.0, 22.0, 22.0);
        [card addSubview:closeBtn];

        cursorY -= gap;
    }

    [panel orderFrontRegardless];
    atomic_store_explicit(&gBubblesWindowID, (uint32_t)panel.windowNumber, memory_order_release);
}

- (void)onDismissOne:(DeskDiveBubbleDismissButton *)sender {
    NSString *bid = sender.bubbleId ?: @"";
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
    [self hidePanel];
    if (gDismissCallback) {
        gDismissCallback("");
    }
}

- (void)hidePanel {
    if (panel) {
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
        [ctrl hidePanel];
    });
}
