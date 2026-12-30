#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>

static _Atomic uint32_t gTeleprompterWindowID = 0;

uint32_t deskdive_teleprompter_active_window_id(void) {
    return atomic_load_explicit(&gTeleprompterWindowID, memory_order_acquire);
}

@interface DeskDiveTeleprompterPanel : NSPanel
@end

@implementation DeskDiveTeleprompterPanel
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return NO; }
@end

@interface DeskDiveTeleprompterController : NSObject {
@public
    DeskDiveTeleprompterPanel *panel;
    NSTextField *titleLabel;
    NSTextField *fileBadge;
    NSButton *playButton;
    NSTextField *speedLabel;
    NSScrollView *scrollView;
    NSTextView *textView;
    NSTimer *scrollTimer;
    BOOL playing;
    double speed;
    double fontSize;
}
@end

@implementation DeskDiveTeleprompterController

- (instancetype)init {
    self = [super init];
    if (!self) return nil;
    speed = 1.0;
    fontSize = 15.0;
    playing = NO;
    return self;
}

- (void)ensurePanel {
    if (panel) return;
    NSRect screenFrame = NSScreen.mainScreen ? NSScreen.mainScreen.visibleFrame
                                             : NSMakeRect(0, 0, 1440, 900);
    CGFloat w = 360.0;
    CGFloat h = 236.0;
    NSRect frame = NSMakeRect(
        NSMaxX(screenFrame) - w - 24.0,
        NSMinY(screenFrame) + 24.0,
        w,
        h
    );

    NSWindowStyleMask mask =
        NSWindowStyleMaskBorderless | NSWindowStyleMaskResizable | NSWindowStyleMaskNonactivatingPanel;
    panel = [[DeskDiveTeleprompterPanel alloc] initWithContentRect:frame
                                                         styleMask:mask
                                                           backing:NSBackingStoreBuffered
                                                             defer:NO];
    panel.opaque = NO;
    panel.backgroundColor = [NSColor clearColor];
    panel.hasShadow = YES;
    panel.hidesOnDeactivate = NO;
    panel.movableByWindowBackground = YES;
    panel.level = NSStatusWindowLevel;
    panel.collectionBehavior =
        NSWindowCollectionBehaviorCanJoinAllSpaces
        | NSWindowCollectionBehaviorStationary
        | NSWindowCollectionBehaviorFullScreenAuxiliary;
    panel.sharingType = NSWindowSharingNone;
    panel.minSize = NSMakeSize(280.0, 160.0);
    panel.releasedWhenClosed = NO;

    NSVisualEffectView *fx = [[NSVisualEffectView alloc] initWithFrame:NSMakeRect(0, 0, w, h)];
    fx.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    fx.material = NSVisualEffectMaterialPopover;
    fx.blendingMode = NSVisualEffectBlendingModeBehindWindow;
    fx.state = NSVisualEffectStateActive;
    fx.appearance = [NSAppearance appearanceNamed:NSAppearanceNameAqua];
    fx.wantsLayer = YES;
    fx.layer.cornerRadius = 14.0;
    fx.layer.masksToBounds = YES;
    fx.layer.borderWidth = 1.0;
    fx.layer.borderColor = [[NSColor colorWithCalibratedWhite:0.0 alpha:0.08] CGColor];
    panel.contentView = fx;

    CGFloat headerH = 38.0;
    NSView *header = [[NSView alloc] initWithFrame:NSMakeRect(0, h - headerH, w, headerH)];
    header.autoresizingMask = NSViewWidthSizable | NSViewMinYMargin;
    [fx addSubview:header];

    titleLabel = [NSTextField labelWithString:@"Teleprompter"];
    titleLabel.font = [NSFont systemFontOfSize:12.0 weight:NSFontWeightSemibold];
    titleLabel.textColor = [NSColor colorWithCalibratedWhite:0.10 alpha:1.0];
    titleLabel.frame = NSMakeRect(12, 10, 84, 18);
    [header addSubview:titleLabel];

    fileBadge = [NSTextField labelWithString:@"notes.md"];
    fileBadge.font = [NSFont monospacedSystemFontOfSize:10.5 weight:NSFontWeightRegular];
    fileBadge.textColor = [NSColor colorWithCalibratedWhite:0.42 alpha:1.0];
    fileBadge.lineBreakMode = NSLineBreakByTruncatingMiddle;
    fileBadge.frame = NSMakeRect(96, 10, 86, 16);
    [header addSubview:fileBadge];

    playButton = [NSButton buttonWithTitle:@"▶" target:self action:@selector(onTogglePlay:)];
    playButton.bezelStyle = NSBezelStyleInline;
    playButton.frame = NSMakeRect(w - 172, 8, 24, 22);
    playButton.autoresizingMask = NSViewMinXMargin;
    [header addSubview:playButton];

    NSButton *slower = [NSButton buttonWithTitle:@"-" target:self action:@selector(onSpeedDown:)];
    slower.bezelStyle = NSBezelStyleInline;
    slower.frame = NSMakeRect(w - 146, 8, 18, 22);
    slower.autoresizingMask = NSViewMinXMargin;
    [header addSubview:slower];

    speedLabel = [NSTextField labelWithString:@"1.0×"];
    speedLabel.font = [NSFont monospacedDigitSystemFontOfSize:10.5 weight:NSFontWeightMedium];
    speedLabel.alignment = NSTextAlignmentCenter;
    speedLabel.frame = NSMakeRect(w - 128, 10, 32, 16);
    speedLabel.autoresizingMask = NSViewMinXMargin;
    [header addSubview:speedLabel];

    NSButton *faster = [NSButton buttonWithTitle:@"+" target:self action:@selector(onSpeedUp:)];
    faster.bezelStyle = NSBezelStyleInline;
    faster.frame = NSMakeRect(w - 96, 8, 18, 22);
    faster.autoresizingMask = NSViewMinXMargin;
    [header addSubview:faster];

    NSButton *smaller = [NSButton buttonWithTitle:@"A-" target:self action:@selector(onFontDown:)];
    smaller.bezelStyle = NSBezelStyleInline;
    smaller.frame = NSMakeRect(w - 74, 8, 22, 22);
    smaller.autoresizingMask = NSViewMinXMargin;
    [header addSubview:smaller];

    NSButton *larger = [NSButton buttonWithTitle:@"A+" target:self action:@selector(onFontUp:)];
    larger.bezelStyle = NSBezelStyleInline;
    larger.frame = NSMakeRect(w - 50, 8, 22, 22);
    larger.autoresizingMask = NSViewMinXMargin;
    [header addSubview:larger];

    NSButton *closeBtn = [NSButton buttonWithTitle:@"×" target:self action:@selector(onHide:)];
    closeBtn.bezelStyle = NSBezelStyleInline;
    closeBtn.frame = NSMakeRect(w - 26, 8, 18, 22);
    closeBtn.autoresizingMask = NSViewMinXMargin;
    [header addSubview:closeBtn];

    NSBox *divider = [[NSBox alloc] initWithFrame:NSMakeRect(0, h - headerH, w, 1)];
    divider.boxType = NSBoxSeparator;
    divider.autoresizingMask = NSViewWidthSizable | NSViewMinYMargin;
    [fx addSubview:divider];

    scrollView = [[NSScrollView alloc] initWithFrame:NSMakeRect(12, 10, w - 24, h - headerH - 16)];
    scrollView.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    scrollView.hasVerticalScroller = YES;
    scrollView.drawsBackground = NO;

    NSSize contentSize = scrollView.contentSize;
    textView = [[NSTextView alloc] initWithFrame:NSMakeRect(0, 0, contentSize.width, contentSize.height)];
    textView.minSize = NSMakeSize(0.0, contentSize.height);
    textView.maxSize = NSMakeSize(CGFLOAT_MAX, CGFLOAT_MAX);
    textView.verticallyResizable = YES;
    textView.horizontallyResizable = NO;
    textView.editable = NO;
    textView.selectable = YES;
    textView.drawsBackground = NO;
    textView.textContainerInset = NSMakeSize(4, 8);
    textView.textContainer.containerSize = NSMakeSize(contentSize.width, CGFLOAT_MAX);
    textView.textContainer.widthTracksTextView = YES;
    textView.autoresizingMask = NSViewWidthSizable;
    scrollView.documentView = textView;
    [fx addSubview:scrollView];
}

- (void)applyBodyText:(NSString *)body {
    if (!textView) return;
    NSString *text = body ?: @"";
    NSMutableParagraphStyle *para = [[NSMutableParagraphStyle alloc] init];
    para.lineSpacing = 4.0;
    para.paragraphSpacing = 8.0;
    NSDictionary *attrs = @{
        NSFontAttributeName: [NSFont systemFontOfSize:(CGFloat)fontSize weight:NSFontWeightMedium],
        NSForegroundColorAttributeName: [NSColor colorWithCalibratedWhite:0.10 alpha:1.0],
        NSParagraphStyleAttributeName: para,
    };
    NSAttributedString *attr = [[NSAttributedString alloc] initWithString:text attributes:attrs];
    [textView.textStorage setAttributedString:attr];
    [textView.layoutManager ensureLayoutForTextContainer:textView.textContainer];
    [textView sizeToFit];
    [textView setNeedsDisplay:YES];
}

- (void)syncControls {
    if (playButton) playButton.title = playing ? @"⏸" : @"▶";
    if (speedLabel) speedLabel.stringValue = [NSString stringWithFormat:@"%.1f×", speed];
    if (textView) {
        [self applyBodyText:textView.string];
    }
}

- (void)updateTimer {
    if (playing && !scrollTimer) {
        scrollTimer = [NSTimer scheduledTimerWithTimeInterval:(1.0 / 30.0)
                                                       target:self
                                                     selector:@selector(onScrollTick:)
                                                     userInfo:nil
                                                      repeats:YES];
    } else if (!playing && scrollTimer) {
        [scrollTimer invalidate];
        scrollTimer = nil;
    }
}

- (void)onScrollTick:(NSTimer *)timer {
    (void)timer;
    if (!playing || !scrollView || !textView) return;
    NSClipView *clip = scrollView.contentView;
    NSPoint origin = clip.bounds.origin;
    CGFloat docH = NSHeight(textView.frame);
    CGFloat visH = NSHeight(clip.bounds);
    CGFloat maxY = MAX(0.0, docH - visH);
    CGFloat nextY = origin.y + (CGFloat)(28.0 * speed / 30.0);
    if (nextY >= maxY) {
        nextY = maxY;
        playing = NO;
        [self updateTimer];
        [self syncControls];
    }
    [clip scrollToPoint:NSMakePoint(origin.x, nextY)];
    [scrollView reflectScrolledClipView:clip];
}

- (void)onTogglePlay:(id)sender {
    (void)sender;
    playing = !playing;
    [self syncControls];
    [self updateTimer];
}

- (void)onSpeedUp:(id)sender {
    (void)sender;
    speed = MIN(2.5, speed + 0.25);
    [self syncControls];
}

- (void)onSpeedDown:(id)sender {
    (void)sender;
    speed = MAX(0.5, speed - 0.25);
    [self syncControls];
}

- (void)onFontUp:(id)sender {
    (void)sender;
    fontSize = MIN(28.0, fontSize + 2.0);
    [self syncControls];
}

- (void)onFontDown:(id)sender {
    (void)sender;
    fontSize = MAX(12.0, fontSize - 2.0);
    [self syncControls];
}

- (void)onHide:(id)sender {
    (void)sender;
    playing = NO;
    [self updateTimer];
    if (panel) [panel orderOut:nil];
    atomic_store_explicit(&gTeleprompterWindowID, 0, memory_order_release);
}

@end

static DeskDiveTeleprompterController *sharedController(void) {
    static DeskDiveTeleprompterController *ctrl = nil;
    if (!ctrl) ctrl = [[DeskDiveTeleprompterController alloc] init];
    return ctrl;
}

static void onMain(dispatch_block_t block) {
    if ([NSThread isMainThread]) {
        block();
    } else {
        dispatch_async(dispatch_get_main_queue(), block);
    }
}

void deskdive_teleprompter_show_text(const char *title_utf8, const char *body_utf8) {
    NSString *title = title_utf8 ? [NSString stringWithUTF8String:title_utf8] : @"notes.md";
    NSString *body = body_utf8 ? [NSString stringWithUTF8String:body_utf8] : @"";
    onMain(^{
        DeskDiveTeleprompterController *ctrl = sharedController();
        [ctrl ensurePanel];
        ctrl->fileBadge.stringValue = title ?: @"notes.md";
        [ctrl applyBodyText:body];
        [ctrl->scrollView.contentView scrollToPoint:NSZeroPoint];
        [ctrl->scrollView reflectScrolledClipView:ctrl->scrollView.contentView];
        [ctrl syncControls];
        [ctrl->panel orderFrontRegardless];
        NSInteger num = ctrl->panel.windowNumber;
        atomic_store_explicit(&gTeleprompterWindowID, num > 0 ? (uint32_t)num : 0, memory_order_release);
    });
}

void deskdive_teleprompter_set_playing(bool playing_flag) {
    onMain(^{
        DeskDiveTeleprompterController *ctrl = sharedController();
        ctrl->playing = playing_flag ? YES : NO;
        [ctrl syncControls];
        [ctrl updateTimer];
    });
}

void deskdive_teleprompter_set_speed(double new_speed) {
    onMain(^{
        DeskDiveTeleprompterController *ctrl = sharedController();
        ctrl->speed = fmin(2.5, fmax(0.5, new_speed));
        [ctrl syncControls];
    });
}

void deskdive_teleprompter_set_font_size(double new_pt) {
    onMain(^{
        DeskDiveTeleprompterController *ctrl = sharedController();
        ctrl->fontSize = fmin(28.0, fmax(12.0, new_pt));
        [ctrl syncControls];
    });
}

void deskdive_teleprompter_hide(void) {
    onMain(^{
        [sharedController() onHide:nil];
    });
}
