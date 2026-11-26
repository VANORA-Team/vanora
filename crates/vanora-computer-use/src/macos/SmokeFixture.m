#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>

#include <stdio.h>
#include <string.h>

static void Signal(const char *message) {
    puts(message);
    fflush(stdout);
}

static NSDictionary *WindowServerEntry(NSWindow *window) {
    NSArray<NSDictionary *> *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
    for (NSDictionary *entry in windows) {
        if ([entry[(__bridge NSString *)kCGWindowNumber] integerValue] == window.windowNumber) {
            return entry;
        }
    }
    return nil;
}

static CGRect WindowServerBounds(NSWindow *window) {
    NSDictionary *bounds = WindowServerEntry(window)[(__bridge NSString *)kCGWindowBounds];
    CGRect rect;
    return bounds && CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)bounds, &rect)
        ? rect : CGRectNull;
}

static CGDirectDisplayID ScreenDisplay(NSScreen *screen) {
    return [screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue];
}

static CGDirectDisplayID PlaceFixtureOnNegativeDisplay(NSWindow *window) {
    NSSize size = window.frame.size;
    for (NSScreen *screen in NSScreen.screens) {
        const CGDirectDisplayID display = ScreenDisplay(screen);
        if (display == kCGNullDirectDisplay) continue;
        const CGRect bounds = CGDisplayBounds(display);
        const NSRect visible = screen.visibleFrame;
        const BOOL negativeX = CGRectGetMinX(bounds) < 0;
        const BOOL negativeY = CGRectGetMinY(bounds) < 0;
        if ((!negativeX && !negativeY) || NSWidth(visible) < size.width || NSHeight(visible) < size.height) continue;

        NSPoint origin = NSMakePoint(negativeX ? NSMinX(visible) : NSMidX(visible) - size.width / 2,
            negativeY ? NSMaxY(visible) - size.height : NSMidY(visible) - size.height / 2);
        // AppKit uses bottom-left origins and Quartz reports them from the top-left.
        const CGFloat quartzX = CGRectGetMinX(bounds) + origin.x - NSMinX(screen.frame);
        const CGFloat quartzY = CGRectGetMinY(bounds) + NSMaxY(screen.frame) - origin.y - size.height;
        if (quartzX < 0 || quartzY < 0) {
            [window setFrameOrigin:origin];
            return display;
        }
    }
    return kCGNullDirectDisplay;
}

static void MoveFixture(NSWindow *window) {
    const CGRect before = WindowServerBounds(window);
    NSScreen *screen = window.screen;
    if (CGRectIsNull(before) || !screen) {
        Signal("move-unavailable");
        return;
    }
    NSRect visible = screen.visibleFrame;
    NSRect frame = window.frame;
    NSPoint origin = frame.origin;
    origin.x += NSMidX(frame) <= NSMidX(visible) ? 48 : -48;
    origin.x = MAX(NSMinX(visible), MIN(NSMaxX(visible) - NSWidth(frame), origin.x));
    if (origin.x == frame.origin.x) {
        Signal("move-unavailable");
        return;
    }
    [window setFrameOrigin:origin];
    [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        CGRect after = WindowServerBounds(window);
        if (!CGRectIsNull(after) && CGRectGetMinX(after) != CGRectGetMinX(before)) {
            [timer invalidate];
            Signal("moved");
        }
    }];
}

static void ResizeFixture(NSWindow *window) {
    const CGRect before = WindowServerBounds(window);
    const CGFloat width = CGRectGetWidth(before);
    const NSSize content = window.contentView.bounds.size;
    if (CGRectIsNull(before) || content.width < 304) {
        Signal("resize-unavailable");
        return;
    }
    // Keep the blue marker inside the narrower window and preserve its local coordinates.
    [window setContentSize:NSMakeSize(content.width - 32, content.height)];
    [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        const CGRect after = WindowServerBounds(window);
        if (!CGRectIsNull(after) && CGRectGetWidth(after) < width) {
            [timer invalidate];
            Signal("resized");
        }
    }];
}

static void MiniaturizeFixture(NSWindow *window) {
    [window miniaturize:nil];
    [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        if (window.isMiniaturized && CGRectIsNull(WindowServerBounds(window))) {
            [timer invalidate];
            Signal("miniaturized");
        }
    }];
}

static void RestoreFixture(NSWindow *window) {
    [window deminiaturize:nil];
    [window makeKeyAndOrderFront:nil];
    [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        if (!window.isMiniaturized && !CGRectIsNull(WindowServerBounds(window))) {
            [timer invalidate];
            Signal("restored");
        }
    }];
}

@interface FocusFixturePanel : NSPanel
@end

@implementation FocusFixturePanel
- (void)sendEvent:(NSEvent *)event {
    if (event.type == NSEventTypeKeyDown && event.keyCode == kVK_DownArrow) Signal("panel-arrow");
    [super sendEvent:event];
}
@end

static FocusFixturePanel *ShowFocusPanel(NSWindow *window) {
    const CGRect targetBounds = WindowServerBounds(window);
    NSRect target = window.frame;
    FocusFixturePanel *panel = [[FocusFixturePanel alloc]
        initWithContentRect:NSMakeRect(NSMinX(target) + 24, NSMinY(target) + 32, 166, 85)
        styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
    panel.title = @"Vanora focus panel";
    panel.floatingPanel = YES;
    panel.level = NSFloatingWindowLevel;
    NSTextField *entry = [[NSTextField alloc] initWithFrame:NSMakeRect(10, 30, 145, 22)];
    [panel.contentView addSubview:entry];
    [panel makeFirstResponder:entry];
    [panel makeKeyAndOrderFront:nil];
    [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        NSInteger layer = [WindowServerEntry(panel)[(__bridge NSString *)kCGWindowLayer] integerValue];
        NSInteger targetLayer = [WindowServerEntry(window)[(__bridge NSString *)kCGWindowLayer] integerValue];
        // A floating panel can take key focus without replacing the layer-zero window.
        if (panel.isKeyWindow && NSApplication.sharedApplication.isActive && layer > 0 && targetLayer == 0
            && !CGRectIsNull(targetBounds) && CGRectEqualToRect(WindowServerBounds(window), targetBounds)) {
            [timer invalidate];
            Signal("panel-focused");
        }
    }];
    return panel;
}

@interface FixtureView : NSView
@property BOOL clicked;
@property NSUInteger activationCount;
@property CGDirectDisplayID expectedDisplay;
@end

@implementation FixtureView
- (void)drawRect:(NSRect)dirtyRect {
    NSColor *color = self.clicked ? [NSColor colorWithSRGBRed:0.1 green:0.8 blue:0.2 alpha:1]
        : [NSColor colorWithSRGBRed:0.8 green:0.15 blue:0.3 alpha:1];
    [color setFill];
    NSRectFill(dirtyRect);
    [[NSColor colorWithSRGBRed:0.05 green:0.12 blue:0.95 alpha:1] setFill];
    NSRectFill(NSIntersectionRect(dirtyRect, NSMakeRect(248, 115, 24, 22)));
}
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }
- (void)mouseDown:(NSEvent *)event {
    NSPoint point = [self convertPoint:event.locationInWindow fromView:nil];
    printf("point %.2f %.2f\n", point.x, point.y);
    self.clicked = YES;
    self.needsDisplay = YES;
    Signal("click");
}
- (void)mouseDragged:(NSEvent *)event { (void)event; Signal("drag"); }
- (void)mouseUp:(NSEvent *)event { (void)event; Signal("release"); }
- (void)scrollWheel:(NSEvent *)event { (void)event; Signal("scroll"); }
- (void)keyDown:(NSEvent *)event {
    if (event.keyCode == kVK_DownArrow) {
        Signal(event.modifierFlags & NSEventModifierFlagShift ? "shift-arrow" : "arrow");
    }
    if (event.keyCode == kVK_LeftArrow) Signal("hold-key-down");
    if ([event.characters isEqualToString:@"视觉"]) Signal("text");
}
- (void)keyUp:(NSEvent *)event {
    if (event.keyCode == kVK_LeftArrow) Signal("hold-key-up");
}
- (void)activateFixture:(NSButton *)sender {
    self.activationCount += 1;
    sender.title = [NSString stringWithFormat:@"Vanora press fixture %lu", (unsigned long)self.activationCount];
    Signal("accessible-press");
}
- (void)signalWhenReady:(NSTimer *)timer {
    NSWindow *window = timer.userInfo;
    if (NSApplication.sharedApplication.isActive && window.isKeyWindow && window.isVisible) {
        if (self.expectedDisplay != kCGNullDirectDisplay) {
            const CGRect display = CGDisplayBounds(self.expectedDisplay);
            const CGRect bounds = WindowServerBounds(window);
            if (ScreenDisplay(window.screen) != self.expectedDisplay
                || CGRectIsNull(bounds) || !CGRectContainsRect(display, bounds)
                || (CGRectGetMinX(bounds) >= 0 && CGRectGetMinY(bounds) >= 0)) return;
            [timer invalidate];
            Signal("ready");
            printf("negative-geometry %.17g %.17g %.17g %.17g %.17g %.17g %.17g\n",
                CGRectGetMinX(display), CGRectGetMinY(display), CGRectGetMinX(bounds), CGRectGetMinY(bounds),
                CGRectGetWidth(bounds), CGRectGetHeight(bounds), window.backingScaleFactor);
            fflush(stdout);
            return;
        }
        [timer invalidate];
        Signal("ready");
    }
}
@end

@interface PasteFixtureView : NSTextView
@end

@implementation PasteFixtureView
- (void)paste:(id)sender {
    [super paste:sender];
    if ([self.string isEqualToString:@"Vanora 粘贴 👩‍🚀"]) Signal("paste-text");
}
@end

static void FocusPasteFixture(NSWindow *window, PasteFixtureView *view) {
    NSMenu *bar = [[NSMenu alloc] init];
    NSMenuItem *application = [[NSMenuItem alloc] init];
    application.submenu = [[NSMenu alloc] init];
    [bar addItem:application];
    NSMenuItem *edit = [[NSMenuItem alloc] init];
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Edit"];
    [menu addItemWithTitle:@"Paste" action:@selector(paste:) keyEquivalent:@"v"];
    edit.submenu = menu;
    [bar addItem:edit];
    NSApplication.sharedApplication.mainMenu = bar;
    view.hidden = NO;
    [window makeFirstResponder:view];
    [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        if (window.isKeyWindow && window.firstResponder == view) {
            [timer invalidate];
            Signal("paste-focused");
        }
    }];
}

int main(int argc, const char *argv[]) {
    const BOOL negativeOrigin = argc == 3 && strcmp(argv[2], "--negative-origin") == 0;
    if (argc != 2 && !negativeOrigin) return 2;
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app finishLaunching];
        __block NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 320, 240)
            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskClosable
            backing:NSBackingStoreBuffered defer:NO];
        window.releasedWhenClosed = NO;
        window.title = [NSString stringWithUTF8String:argv[1]];
        FixtureView *view = [[FixtureView alloc] initWithFrame:window.contentView.bounds];
        window.contentView = view;
        NSTextField *label = [NSTextField labelWithString:@"Vanora accessibility fixture"];
        label.frame = NSMakeRect(14, 194, 280, 22);
        [view addSubview:label];
        NSSecureTextField *password = [[NSSecureTextField alloc] initWithFrame:NSMakeRect(14, 18, 180, 24)];
        password.stringValue = @"private-ax-fixture-value";
        [view addSubview:password];
        NSButton *press = [NSButton buttonWithTitle:@"Vanora press fixture" target:view action:@selector(activateFixture:)];
        press.frame = NSMakeRect(14, 155, 188, 26);
        [view addSubview:press];
        NSButton *disabled = [NSButton buttonWithTitle:@"Vanora disabled fixture" target:view action:@selector(activateFixture:)];
        disabled.frame = NSMakeRect(14, 57, 188, 26);
        disabled.enabled = NO;
        [view addSubview:disabled];
        PasteFixtureView *paste = [[PasteFixtureView alloc] initWithFrame:NSMakeRect(14, 94, 210, 27)];
        paste.hidden = YES;
        paste.richText = NO;
        [view addSubview:paste];
        if (negativeOrigin) {
            view.expectedDisplay = PlaceFixtureOnNegativeDisplay(window);
            if (view.expectedDisplay == kCGNullDirectDisplay) {
                fputs("The fixture needs an active display with room for a window at a negative Quartz origin.\n", stderr);
                return 1;
            }
        } else {
            [window center];
        }
        [window makeKeyAndOrderFront:nil];
        [window makeFirstResponder:view];
        [app activate];
        __block FocusFixturePanel *panel = nil;
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            char command[16];
            while (fgets(command, sizeof(command), stdin)) {
                if (strcmp(command, "move\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ MoveFixture(window); });
                } else if (strcmp(command, "resize\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ ResizeFixture(window); });
                } else if (strcmp(command, "minimize\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ MiniaturizeFixture(window); });
                } else if (strcmp(command, "restore\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ RestoreFixture(window); });
                } else if (strcmp(command, "close\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [window close];
                        window = nil;
                        Signal("closed");
                    });
                } else if (strcmp(command, "focus-panel\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ panel = ShowFocusPanel(window); });
                } else if (strcmp(command, "focus-paste\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ FocusPasteFixture(window, paste); });
                } else if (strcmp(command, "focus-main\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [panel orderOut:nil];
                        [window makeKeyAndOrderFront:nil];
                        [window makeFirstResponder:view];
                        [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
                            if (window.isKeyWindow && NSApplication.sharedApplication.isActive && !panel.isVisible) {
                                [timer invalidate];
                                panel = nil;
                                Signal("main-focused");
                            }
                        }];
                    });
                }
            }
        });
        // AX actions are available only after the fixture owns the focus.
        [NSTimer scheduledTimerWithTimeInterval:0.05 target:view selector:@selector(signalWhenReady:) userInfo:window repeats:YES];
        [app run];
    }
    return 0;
}
