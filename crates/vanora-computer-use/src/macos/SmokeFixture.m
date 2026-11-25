#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>

#include <stdio.h>

static void Signal(const char *message) {
    puts(message);
    fflush(stdout);
}

@interface FixtureView : NSView
@property BOOL clicked;
@end

@implementation FixtureView
- (void)drawRect:(NSRect)dirtyRect {
    NSColor *color = self.clicked ? [NSColor colorWithSRGBRed:0.1 green:0.8 blue:0.2 alpha:1]
        : [NSColor colorWithSRGBRed:0.8 green:0.15 blue:0.3 alpha:1];
    [color setFill];
    NSRectFill(dirtyRect);
}
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }
- (void)mouseDown:(NSEvent *)event {
    (void)event;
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
- (void)activateFixture:(id)sender { (void)sender; Signal("accessible-press"); }
@end

int main(int argc, const char *argv[]) {
    if (argc != 2) return 2;
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app finishLaunching];
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 320, 240)
            styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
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
        press.frame = NSMakeRect(14, 155, 132, 26);
        [view addSubview:press];
        NSButton *disabled = [NSButton buttonWithTitle:@"Vanora disabled fixture" target:view action:@selector(activateFixture:)];
        disabled.frame = NSMakeRect(151, 155, 150, 26);
        disabled.enabled = NO;
        [view addSubview:disabled];
        [window center];
        [window makeKeyAndOrderFront:nil];
        [window makeFirstResponder:view];
        [app activate];
        Signal("ready");
        [app run];
    }
    return 0;
}
