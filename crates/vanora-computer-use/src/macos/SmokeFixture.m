#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>

#include <stdio.h>
#include <string.h>

static void Signal(const char *message) {
    puts(message);
    fflush(stdout);
}

static CGRect WindowServerBounds(NSWindow *window) {
    NSArray<NSDictionary *> *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly, kCGNullWindowID));
    for (NSDictionary *entry in windows) {
        if ([entry[(__bridge NSString *)kCGWindowNumber] integerValue] == window.windowNumber) {
            NSDictionary *bounds = entry[(__bridge NSString *)kCGWindowBounds];
            CGRect rect;
            if (bounds && CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)bounds, &rect)) {
                return rect;
            }
        }
    }
    return CGRectNull;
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

static void MiniaturizeFixture(NSWindow *window) {
    [window miniaturize:nil];
    [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
        if (window.isMiniaturized && CGRectIsNull(WindowServerBounds(window))) {
            [timer invalidate];
            Signal("miniaturized");
        }
    }];
}

@interface FixtureView : NSView
@property BOOL clicked;
@property NSUInteger activationCount;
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
    if (event.keyCode == kVK_DownArrow) Signal("arrow");
    if ([event.characters isEqualToString:@"视觉"]) Signal("text");
}
- (void)activateFixture:(NSButton *)sender {
    self.activationCount += 1;
    sender.title = [NSString stringWithFormat:@"Vanora press fixture %lu", (unsigned long)self.activationCount];
    Signal("accessible-press");
}
- (void)signalWhenReady:(NSTimer *)timer {
    NSWindow *window = timer.userInfo;
    if (NSApplication.sharedApplication.isActive && window.isKeyWindow && window.isVisible) {
        [timer invalidate];
        Signal("ready");
    }
}
@end

int main(int argc, const char *argv[]) {
    if (argc != 2) return 2;
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app finishLaunching];
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 320, 240)
            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskMiniaturizable
            backing:NSBackingStoreBuffered defer:NO];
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
        [window center];
        [window makeKeyAndOrderFront:nil];
        [window makeFirstResponder:view];
        [app activate];
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            char command[16];
            while (fgets(command, sizeof(command), stdin)) {
                if (strcmp(command, "move\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ MoveFixture(window); });
                } else if (strcmp(command, "minimize\n") == 0) {
                    dispatch_async(dispatch_get_main_queue(), ^{ MiniaturizeFixture(window); });
                }
            }
        });
        // AX actions are available only after the fixture owns the focus.
        [NSTimer scheduledTimerWithTimeInterval:0.05 target:view selector:@selector(signalWhenReady:) userInfo:window repeats:YES];
        [app run];
    }
    return 0;
}
