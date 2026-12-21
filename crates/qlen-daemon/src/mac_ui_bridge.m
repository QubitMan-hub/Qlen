#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#include <stdint.h>
#include <stdbool.h>

typedef void (*QlenMacTrayCallback)(uint32_t action_id);

// Action IDs matching Rust TrayAction
// 1=SaveReplay, 2=ToggleRecord, 3=DropBookmark, 4=OpenLibrary, 5=OpenSettings, 6=Quit

@interface QlenMacUiController : NSObject
@property (nonatomic, strong) NSStatusItem *statusItem;
@property (nonatomic, strong) NSMenu *menu;
@property (nonatomic, strong) NSMenuItem *statusMenuItem;
@property (nonatomic, strong) NSMenuItem *toggleRecItem;
@property (nonatomic, strong) NSMenuItem *bookmarkItem;
@property (nonatomic, assign) QlenMacTrayCallback callback;

// Capture-excluded floating HUD pill (NSWindowSharingNone)
@property (nonatomic, strong) NSWindow *hudWindow;
@property (nonatomic, strong) NSView *hudDotView;
@property (nonatomic, strong) NSTextField *hudLabel;
@property (nonatomic, strong) NSTimer *toastTimer;
@property (nonatomic, assign) uint32_t restoreMode;
@property (nonatomic, assign) uint64_t restoreElapsed;
@property (nonatomic, assign) bool hudExcluded;
@end

static QlenMacUiController *g_controller = nil;

@implementation QlenMacUiController

- (void)onSaveReplay:(id)sender {
    (void)sender;
    if (self.callback) self.callback(1);
}

- (void)onToggleRecord:(id)sender {
    (void)sender;
    if (self.callback) self.callback(2);
}

- (void)onDropBookmark:(id)sender {
    (void)sender;
    if (self.callback) self.callback(3);
}

- (void)onOpenLibrary:(id)sender {
    (void)sender;
    if (self.callback) self.callback(4);
}

- (void)onOpenSettings:(id)sender {
    (void)sender;
    if (self.callback) self.callback(5);
}

- (void)onQuit:(id)sender {
    (void)sender;
    if (self.callback) self.callback(6);
}

- (void)applyHudMode:(uint32_t)mode elapsed:(uint64_t)elapsed message:(NSString *)message {
    if (!self.hudWindow) return;
    if (self.toastTimer) {
        [self.toastTimer invalidate];
        self.toastTimer = nil;
    }

    if (mode == 0) {
        [self.hudWindow orderOut:nil];
        return;
    }

    NSColor *dotColor = [NSColor colorWithSRGBRed:0.961 green:0.620 blue:0.043 alpha:1.0]; // #F59E0B Amber
    NSString *text = @"ARMED";
    if (mode == 2) {
        dotColor = [NSColor colorWithSRGBRed:1.0 green:0.231 blue:0.188 alpha:1.0]; // #FF3B30 Vermilion
        uint64_t mins = elapsed / 60;
        uint64_t secs = elapsed % 60;
        text = [NSString stringWithFormat:@"REC  %02llu:%02llu", mins, secs];
    } else if (mode == 3) {
        dotColor = [NSColor colorWithSRGBRed:0.133 green:0.773 blue:0.369 alpha:1.0]; // #22C55E Emerald
        text = message && [message length] > 0 ? message : @"Saved";
        __weak QlenMacUiController *weakSelf = self;
        self.toastTimer = [NSTimer scheduledTimerWithTimeInterval:2.0
                                                          repeats:NO
                                                            block:^(NSTimer * _Nonnull timer) {
            (void)timer;
            QlenMacUiController *s = weakSelf;
            if (s) {
                [s applyHudMode:s.restoreMode elapsed:s.restoreElapsed message:nil];
            }
        }];
    }

    self.hudDotView.layer.backgroundColor = [dotColor CGColor];
    [self.hudLabel setStringValue:text];
    [self.hudWindow orderFrontRegardless];
}

@end

static void qlen_mac_run_on_main(dispatch_block_t block) {
    if ([NSThread isMainThread]) {
        block();
    } else {
        dispatch_async(dispatch_get_main_queue(), block);
    }
}

void qlen_mac_ui_init(
    const uint8_t *icon_png,
    size_t icon_len,
    const char *initial_status_utf8,
    bool initially_recording,
    bool is_template_icon,
    QlenMacTrayCallback cb
) {
    @autoreleasepool {
        NSData *iconData = (icon_png && icon_len > 0)
            ? [NSData dataWithBytes:icon_png length:icon_len]
            : nil;
        NSString *statusStr = initial_status_utf8
            ? [NSString stringWithUTF8String:initial_status_utf8]
            : @"Qlen  ·  Idle";

        void (^initBlock)(void) = ^{
            @autoreleasepool {
                NSApplication *app = [NSApplication sharedApplication];
                [app setActivationPolicy:NSApplicationActivationPolicyAccessory];

                QlenMacUiController *ctrl = [[QlenMacUiController alloc] init];
                ctrl.callback = cb;
                ctrl.restoreMode = 0;
                ctrl.restoreElapsed = 0;

                // 1. Native NSStatusItem menu bar icon + flat native NSMenu
                NSStatusItem *item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
                if (iconData && item.button) {
                    NSImage *img = [[NSImage alloc] initWithData:iconData];
                    [img setSize:NSMakeSize(18, 18)];
                    [img setTemplate:is_template_icon ? YES : NO];
                    item.button.image = img;
                    item.button.toolTip = statusStr;
                }
                ctrl.statusItem = item;

            NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Qlen"];
            [menu setAutoenablesItems:NO];

            NSMenuItem *statusItem = [[NSMenuItem alloc] initWithTitle:statusStr action:nil keyEquivalent:@""];
            [statusItem setEnabled:NO];
            [menu addItem:statusItem];
            [menu addItem:[NSMenuItem separatorItem]];

            NSMenuItem *saveReplay = [[NSMenuItem alloc] initWithTitle:@"Save Replay Clip" action:@selector(onSaveReplay:) keyEquivalent:@""];
            [saveReplay setTarget:ctrl];
            [menu addItem:saveReplay];

            NSMenuItem *toggleRec = [[NSMenuItem alloc] initWithTitle:(initially_recording ? @"Stop Recording" : @"Start Recording")
                                                               action:@selector(onToggleRecord:)
                                                        keyEquivalent:@""];
            [toggleRec setTarget:ctrl];
            [menu addItem:toggleRec];

            NSMenuItem *bookmark = [[NSMenuItem alloc] initWithTitle:@"Drop Bookmark" action:@selector(onDropBookmark:) keyEquivalent:@""];
            [bookmark setTarget:ctrl];
            [bookmark setHidden:!initially_recording];
            [menu addItem:bookmark];

            [menu addItem:[NSMenuItem separatorItem]];

            NSMenuItem *openLib = [[NSMenuItem alloc] initWithTitle:@"Open Library" action:@selector(onOpenLibrary:) keyEquivalent:@""];
            [openLib setTarget:ctrl];
            [menu addItem:openLib];

            NSMenuItem *openSet = [[NSMenuItem alloc] initWithTitle:@"Settings" action:@selector(onOpenSettings:) keyEquivalent:@""];
            [openSet setTarget:ctrl];
            [menu addItem:openSet];

            [menu addItem:[NSMenuItem separatorItem]];

            NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit Qlen" action:@selector(onQuit:) keyEquivalent:@"q"];
            [quitItem setTarget:ctrl];
            [menu addItem:quitItem];

            ctrl.menu = menu;
            ctrl.statusMenuItem = statusItem;
            ctrl.toggleRecItem = toggleRec;
            ctrl.bookmarkItem = bookmark;
            item.menu = menu;

            // 2. Capture-excluded floating HUD pill (NSWindowSharingNone)
            NSScreen *screen = [NSScreen mainScreen];
            NSRect visible = screen ? [screen visibleFrame] : NSMakeRect(0, 0, 1440, 900);
            CGFloat pillW = 142.0;
            CGFloat pillH = 28.0;
            NSRect frame = NSMakeRect(
                NSMaxX(visible) - pillW - 18.0,
                NSMaxY(visible) - pillH - 18.0,
                pillW,
                pillH
            );

            NSWindow *win = [[NSWindow alloc] initWithContentRect:frame
                                                        styleMask:NSWindowStyleMaskBorderless
                                                          backing:NSBackingStoreBuffered
                                                            defer:NO];
            [win setOpaque:NO];
            [win setBackgroundColor:[NSColor clearColor]];
            [win setHasShadow:YES];
            [win setIgnoresMouseEvents:YES];
            [win setLevel:NSFloatingWindowLevel];
            [win setCollectionBehavior:(NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary)];
            // Lesson #6: Hardware exclude HUD window from screen capture!
            [win setSharingType:NSWindowSharingNone];
            ctrl.hudExcluded = ([win sharingType] == NSWindowSharingNone);

            NSView *content = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, pillW, pillH)];
            [content setWantsLayer:YES];
            content.layer.cornerRadius = 14.0;
            content.layer.backgroundColor = [[NSColor colorWithSRGBRed:0.090 green:0.102 blue:0.129 alpha:0.92] CGColor]; // #171A21
            content.layer.borderWidth = 1.0;
            content.layer.borderColor = [[NSColor colorWithSRGBRed:0.20 green:0.22 blue:0.26 alpha:0.85] CGColor];

            NSView *dot = [[NSView alloc] initWithFrame:NSMakeRect(10, 10, 8, 8)];
            [dot setWantsLayer:YES];
            dot.layer.cornerRadius = 4.0;
            dot.layer.backgroundColor = [[NSColor colorWithSRGBRed:0.961 green:0.620 blue:0.043 alpha:1.0] CGColor];
            [content addSubview:dot];

            NSTextField *label = [[NSTextField alloc] initWithFrame:NSMakeRect(24, 5, pillW - 32, 18)];
            [label setBezeled:NO];
            [label setDrawsBackground:NO];
            [label setEditable:NO];
            [label setSelectable:NO];
            [label setTextColor:[NSColor colorWithSRGBRed:0.957 green:0.957 blue:0.961 alpha:1.0]]; // #F4F4F5
            [label setFont:[NSFont monospacedDigitSystemFontOfSize:11.5 weight:NSFontWeightSemibold]];
            [label setStringValue:@""];
            [content addSubview:label];

            [win setContentView:content];
            ctrl.hudWindow = win;
            ctrl.hudDotView = dot;
            ctrl.hudLabel = label;

            g_controller = ctrl;
        }
    };

        if ([NSThread isMainThread]) {
            initBlock();
        } else {
            dispatch_sync(dispatch_get_main_queue(), initBlock);
        }
    }
}

void qlen_mac_tray_update(
    const uint8_t *icon_png,
    size_t icon_len,
    const char *status_utf8,
    bool is_recording,
    bool is_template_icon
) {
    @autoreleasepool {
        NSData *iconData = (icon_png && icon_len > 0)
            ? [NSData dataWithBytes:icon_png length:icon_len]
            : nil;
        NSString *statusStr = status_utf8
            ? [NSString stringWithUTF8String:status_utf8]
            : @"Qlen";

        qlen_mac_run_on_main(^{
            @autoreleasepool {
                QlenMacUiController *ctrl = g_controller;
                if (!ctrl) return;
                if (iconData && ctrl.statusItem.button) {
                    NSImage *img = [[NSImage alloc] initWithData:iconData];
                    [img setSize:NSMakeSize(18, 18)];
                    [img setTemplate:is_template_icon ? YES : NO];
                    ctrl.statusItem.button.image = img;
                }
                if (ctrl.statusItem.button) {
                    ctrl.statusItem.button.toolTip = statusStr;
                }
                if (ctrl.statusMenuItem) {
                    [ctrl.statusMenuItem setTitle:statusStr];
                }
                if (ctrl.toggleRecItem) {
                    [ctrl.toggleRecItem setTitle:(is_recording ? @"Stop Recording" : @"Start Recording")];
                }
                if (ctrl.bookmarkItem) {
                    [ctrl.bookmarkItem setHidden:!is_recording];
                }
            }
        });
    }
}

// mode: 0=Hidden, 1=Armed, 2=Recording, 3=SavedToast
void qlen_mac_hud_update(uint32_t mode, uint64_t elapsed_secs, const char *message_utf8) {
    @autoreleasepool {
        NSString *msg = message_utf8 ? [NSString stringWithUTF8String:message_utf8] : nil;
        qlen_mac_run_on_main(^{
            @autoreleasepool {
                QlenMacUiController *ctrl = g_controller;
                if (!ctrl) return;
                if (mode != 3) {
                    ctrl.restoreMode = mode;
                    ctrl.restoreElapsed = elapsed_secs;
                    // Do not let the 1s recording timer cancel an active 2s SavedToast.
                    if (ctrl.toastTimer != nil && mode == 2) {
                        return;
                    }
                }
                [ctrl applyHudMode:mode elapsed:elapsed_secs message:msg];
            }
        });
    }
}

bool qlen_mac_hud_is_excluded(void) {
    return g_controller ? g_controller.hudExcluded : false;
}

void qlen_mac_run_event_loop(void) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app run];
    }
}

void qlen_mac_stop_event_loop(void) {
    qlen_mac_run_on_main(^{
        @autoreleasepool {
            if (g_controller) {
                if (g_controller.toastTimer) {
                    [g_controller.toastTimer invalidate];
                    g_controller.toastTimer = nil;
                }
                if (g_controller.hudWindow) {
                    [g_controller.hudWindow orderOut:nil];
                    g_controller.hudWindow = nil;
                }
                if (g_controller.statusItem) {
                    [[NSStatusBar systemStatusBar] removeStatusItem:g_controller.statusItem];
                    g_controller.statusItem = nil;
                }
                g_controller = nil;
            }
            NSApplication *app = [NSApplication sharedApplication];
            [app stop:nil];
            // Post a synthetic no-op event so `[NSApp run]` wakes up immediately.
            NSEvent *ev = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                             location:NSZeroPoint
                                        modifierFlags:0
                                            timestamp:0
                                         windowNumber:0
                                              context:nil
                                              subtype:0
                                                data1:0
                                                data2:0];
            if (ev) {
                [app postEvent:ev atStart:YES];
            }
        }
    });
}
