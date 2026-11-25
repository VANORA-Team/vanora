#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#import <CoreFoundation/CFFileDescriptor.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <dispatch/dispatch.h>

#include <errno.h>
#include <math.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static NSString *savedTarget;
static CGRect savedRect;
static NSArray *savedDisplays;
static size_t savedWidth;
static size_t savedHeight;
static uint64_t revision;

static BOOL heldMouse;
static CGPoint heldPoint;
static CGEventType heldMouseUp;
static CGMouseButton heldButton;
static BOOL heldKey;
static CGKeyCode heldKeyCode;
static CGEventFlags heldFlags;
static NSString *heldKeyText;

static BOOL desktopSessionEnded;
static BOOL screenAccessLost;
static BOOL inputPreviouslyAuthorized;
static BOOL inputAccessLost;

static BOOL ReleaseInput(void);

static NSDictionary *Result(id value) {
    return @{@"result": value ?: NSNull.null};
}

static NSDictionary *Failure(NSString *code, NSString *message, BOOL uncertain) {
    return @{@"error": @{
        @"code": code,
        @"message": message,
        @"delivery": uncertain ? @"unknown" : @"not_sent",
    }};
}

static NSArray<NSDictionary *> *WindowInfo(void) {
    return CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
}

static CGRect WindowBounds(NSDictionary *info) {
    CGRect rect = CGRectNull;
    NSDictionary *bounds = info[(__bridge NSString *)kCGWindowBounds];
    if (bounds) {
        CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)bounds, &rect);
    }
    return rect;
}

static NSArray *DisplaySnapshot(void) {
    CGDirectDisplayID ids[64];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(64, ids, &count) != kCGErrorSuccess) {
        return nil;
    }
    NSMutableArray *snapshot = [NSMutableArray arrayWithCapacity:count];
    for (uint32_t i = 0; i < count; i++) {
        const CGDirectDisplayID display = ids[i];
        const CGRect bounds = CGDisplayBounds(display);
        [snapshot addObject:@[@(display), @(bounds.origin.x), @(bounds.origin.y),
            @(bounds.size.width), @(bounds.size.height), @(CGDisplayPixelsWide(display)),
            @(CGDisplayPixelsHigh(display)), @(CGDisplayRotation(display))]];
    }
    return snapshot;
}

static void InvalidateDesktop(void) {
    savedTarget = nil;
    (void)ReleaseInput();
}

static void EndDesktopSession(void) {
    if (!desktopSessionEnded) {
        desktopSessionEnded = YES;
        InvalidateDesktop();
    }
}

static BOOL DesktopActive(void) {
    if (desktopSessionEnded) {
        return NO;
    }
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    BOOL active = [session[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue]
        && ![session[@"CGSSessionScreenIsLocked"] boolValue];
    if (!active) {
        EndDesktopSession();
    }
    return active;
}

static BOOL ScreenAuthorized(void) {
    if (!DesktopActive() || screenAccessLost) {
        return NO;
    }
    if (CGPreflightScreenCaptureAccess()) {
        return YES;
    }
    screenAccessLost = YES;
    InvalidateDesktop();
    return NO;
}

static NSString *WindowID(CGWindowID window, pid_t pid) {
    NSRunningApplication *owner = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    NSTimeInterval launch = owner.launchDate.timeIntervalSince1970;
    return [NSString stringWithFormat:@"window:%u:%d:%.6f", window, pid, launch];
}

static NSDictionary *WindowForTarget(NSArray<NSDictionary *> *windows, NSString *target) {
    for (NSDictionary *window in windows) {
        CGWindowID windowId = [window[(__bridge NSString *)kCGWindowNumber] unsignedIntValue];
        pid_t pid = [window[(__bridge NSString *)kCGWindowOwnerPID] intValue];
        if ([target isEqualToString:WindowID(windowId, pid)]) {
            return window;
        }
    }
    return nil;
}

static NSString *DisplayID(CGDirectDisplayID display) {
    return [NSString stringWithFormat:@"display:%u", display];
}

static BOOL WaitForCapture(dispatch_semaphore_t completion, CFTimeInterval timeout) {
    NSProcessInfo *process = NSProcessInfo.processInfo;
    const NSTimeInterval deadline = process.systemUptime + timeout;
    do {
        // The helper stays responsive to frame callbacks delivered to the main run loop.
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, true);
        if (dispatch_semaphore_wait(completion, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_MSEC)) == 0) {
            return YES;
        }
    } while (process.systemUptime < deadline);
    return NO;
}

static SCShareableContent *ShareableContent(void) {
    __block SCShareableContent *content;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES
        onScreenWindowsOnly:YES completionHandler:^(SCShareableContent *value, NSError *error) {
            if (!error) {
                content = value;
            }
            dispatch_semaphore_signal(done);
        }];
    if (!WaitForCapture(done, 5)) {
        return nil;
    }
    return content;
}

static NSDictionary *Targets(void) {
    if (!ScreenAuthorized()) {
        return Failure(@"permission_denied", @"The desktop session is locked or Screen Recording permission is missing.", NO);
    }
    SCShareableContent *content = ShareableContent();
    if (!ScreenAuthorized()) {
        return Failure(@"permission_denied", @"Screen Recording or the desktop session ended while listing targets.", NO);
    }
    if (!content) {
        return Failure(@"capture_unavailable", @"ScreenCaptureKit did not provide shareable desktop content.", NO);
    }
    NSMutableArray *targets = [NSMutableArray array];
    for (SCDisplay *display in content.displays) {
        NSString *title = [NSString stringWithFormat:@"Display %u", display.displayID];
        for (NSScreen *screen in NSScreen.screens) {
            if ([screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue] == display.displayID) {
                title = screen.localizedName;
                break;
            }
        }
        [targets addObject:@{@"id": DisplayID(display.displayID), @"kind": @"display", @"title": title}];
    }
    for (SCWindow *window in content.windows) {
        if (!window.owningApplication || window.windowLayer != 0 || CGRectIsEmpty(window.frame)) {
            continue;
        }
        NSString *identifier = WindowID(window.windowID, window.owningApplication.processID);
        NSString *title = window.title.length ? window.title : window.owningApplication.applicationName;
        [targets addObject:@{@"id": identifier, @"kind": @"window", @"title": title ?: @"Window"}];
    }
    return Result(targets);
}

static NSData *ScreenshotPNG(SCContentFilter *filter, CGRect rect) {
    SCStreamConfiguration *configuration = [SCStreamConfiguration new];
    const double scale = [filter respondsToSelector:@selector(pointPixelScale)]
        ? MAX(1.0, filter.pointPixelScale) : 1.0;
    const double width = rect.size.width * scale;
    const double height = rect.size.height * scale;
    if (!isfinite(width) || !isfinite(height) || width < 1 || height < 1) {
        return nil;
    }
    // A bounded frame keeps both encoding and the helper pipe responsive.
    const double fit = MIN(1.0, MIN(4096 / width, 4096 / height));
    configuration.width = (NSUInteger)MAX(1.0, floor(width * fit));
    configuration.height = (NSUInteger)MAX(1.0, floor(height * fit));
    if ([configuration respondsToSelector:@selector(setIgnoreShadowsSingleWindow:)]) {
        configuration.ignoreShadowsSingleWindow = YES;
    }
    if ([configuration respondsToSelector:@selector(setIgnoreGlobalClipSingleWindow:)]) {
        configuration.ignoreGlobalClipSingleWindow = YES;
    }
    configuration.showsCursor = NO;

    __block NSData *png;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    [SCScreenshotManager captureImageWithFilter:filter configuration:configuration
        completionHandler:^(CGImageRef image, NSError *error) {
            if (image && !error && CGImageGetWidth(image) == configuration.width
                && CGImageGetHeight(image) == configuration.height) {
                NSMutableData *data = [NSMutableData data];
                CGImageDestinationRef destination = CGImageDestinationCreateWithData(
                    (__bridge CFMutableDataRef)data, CFSTR("public.png"), 1, NULL);
                if (destination) {
                    CGImageDestinationAddImage(destination, image, NULL);
                    if (CGImageDestinationFinalize(destination)) {
                        png = data;
                    }
                    CFRelease(destination);
                }
            }
            dispatch_semaphore_signal(done);
        }];
    if (!WaitForCapture(done, 6)) {
        return nil;
    }
    if (png.length > 20 * 1024 * 1024) {
        return nil;
    }
    savedWidth = configuration.width;
    savedHeight = configuration.height;
    return png;
}

static NSDictionary *Capture(NSString *target) {
    savedTarget = nil;
    if (!ScreenAuthorized()) {
        return Failure(@"permission_denied", @"The desktop session is locked or Screen Recording permission is missing.", NO);
    }
    SCShareableContent *content = ShareableContent();
    if (!content) {
        return Failure(@"capture_unavailable", @"ScreenCaptureKit did not provide shareable desktop content.", NO);
    }
    SCContentFilter *filter;
    CGRect rect = CGRectNull;
    BOOL windowCapture = NO;
    for (SCDisplay *display in content.displays) {
        if ([target isEqualToString:DisplayID(display.displayID)]) {
            filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            rect = CGDisplayBounds(display.displayID);
            break;
        }
    }
    if (!filter) {
        for (SCWindow *window in content.windows) {
            if (window.owningApplication && [target isEqualToString:WindowID(window.windowID, window.owningApplication.processID)]) {
                rect = WindowBounds(WindowForTarget(WindowInfo(), target));
                filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:window];
                windowCapture = YES;
                break;
            }
        }
    }
    if (!filter || CGRectIsEmpty(rect)) {
        return Failure(@"target_changed", @"The selected desktop target is no longer visible.", NO);
    }
    NSArray *displays = DisplaySnapshot();
    NSData *png = ScreenshotPNG(filter, rect);
    if (!ScreenAuthorized()) {
        return Failure(@"permission_denied", @"Screen Recording or the desktop session ended while capturing.", NO);
    }
    if (displays && ![displays isEqualToArray:DisplaySnapshot()]) {
        return Failure(@"target_changed", @"The display layout changed while taking the screenshot.", NO);
    }
    // A window can move during the asynchronous capture without changing the display layout.
    if (windowCapture) {
        NSDictionary *window = WindowForTarget(WindowInfo(), target);
        if (!CGRectEqualToRect(rect, WindowBounds(window))) {
            return Failure(@"target_changed", @"The selected window moved, changed size, or closed during capture.", NO);
        }
    }
    if (!png || !displays) {
        return Failure(@"capture_unavailable", @"ScreenCaptureKit could not capture the selected target.", NO);
    }
    savedTarget = target;
    savedRect = rect;
    savedDisplays = displays;
    revision++;
    return Result(@{@"png": [png base64EncodedStringWithOptions:0],
        @"x": @((int32_t)floor(rect.origin.x)), @"y": @((int32_t)floor(rect.origin.y)),
        @"width": @(savedWidth), @"height": @(savedHeight), @"revision": @(revision)});
}

static BOOL InputAuthorized(void) {
    if (!DesktopActive() || inputAccessLost) {
        return NO;
    }
    BOOL allowed = CGPreflightPostEventAccess() && AXIsProcessTrusted();
    if (allowed) {
        inputPreviouslyAuthorized = YES;
    } else if (inputPreviouslyAuthorized) {
        inputAccessLost = YES;
        (void)ReleaseInput();
    }
    return allowed;
}

static BOOL PostMouse(CGEventType type, CGPoint point, CGMouseButton button, int64_t clickState) {
    CGEventRef event = CGEventCreateMouseEvent(NULL, type, point, button);
    if (!event) {
        return NO;
    }
    if (clickState > 0) {
        CGEventSetIntegerValueField(event, kCGMouseEventClickState, clickState);
    }
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return YES;
}

static BOOL PostKey(CGKeyCode code, CGEventFlags flags, BOOL down, NSString *text) {
    CGEventRef event = CGEventCreateKeyboardEvent(NULL, code, down);
    if (!event) {
        return NO;
    }
    CGEventFlags modifier = 0;
    switch (code) {
        case kVK_Shift: modifier = kCGEventFlagMaskShift; break;
        case kVK_Control: modifier = kCGEventFlagMaskControl; break;
        case kVK_Option: modifier = kCGEventFlagMaskAlternate; break;
        case kVK_Command: modifier = kCGEventFlagMaskCommand; break;
    }
    if (modifier) {
        CGEventSetType(event, kCGEventFlagsChanged);
        flags = down ? flags | modifier : flags & ~modifier;
    }
    CGEventSetFlags(event, flags);
    if (text.length) {
        UniChar value[16];
        if (text.length > sizeof(value) / sizeof(value[0])) {
            CFRelease(event);
            return NO;
        }
        [text getCharacters:value range:NSMakeRange(0, text.length)];
        CGEventKeyboardSetUnicodeString(event, text.length, value);
    }
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return YES;
}

static BOOL ReleaseInput(void) {
    if ((heldMouse || heldKey) && !CGPreflightPostEventAccess()) {
        return NO;
    }
    if (heldMouse && PostMouse(heldMouseUp, heldPoint, heldButton, 0)) {
        heldMouse = NO;
    }
    if (heldKey && PostKey(heldKeyCode, heldFlags, NO, heldKeyText)) {
        heldKey = NO;
        heldKeyText = nil;
    }
    return !heldMouse && !heldKey;
}

static BOOL KeyCode(NSString *key, CGKeyCode *result, CGEventFlags *mods) {
    NSDictionary *special = @{@"Enter": @(kVK_Return), @"Tab": @(kVK_Tab),
        @"Backspace": @(kVK_Delete), @"Delete": @(kVK_ForwardDelete), @"Escape": @(kVK_Escape),
        @"Space": @(kVK_Space), @"Home": @(kVK_Home), @"End": @(kVK_End),
        @"PageUp": @(kVK_PageUp), @"PageDown": @(kVK_PageDown), @"ArrowLeft": @(kVK_LeftArrow),
        @"ArrowRight": @(kVK_RightArrow), @"ArrowUp": @(kVK_UpArrow), @"ArrowDown": @(kVK_DownArrow),
        @"F1": @(kVK_F1), @"F2": @(kVK_F2), @"F3": @(kVK_F3), @"F4": @(kVK_F4), @"F5": @(kVK_F5),
        @"F6": @(kVK_F6), @"F7": @(kVK_F7), @"F8": @(kVK_F8), @"F9": @(kVK_F9), @"F10": @(kVK_F10),
        @"F11": @(kVK_F11), @"F12": @(kVK_F12), @"Shift": @(kVK_Shift), @"Ctrl": @(kVK_Control),
        @"Alt": @(kVK_Option), @"Meta": @(kVK_Command)};
    NSNumber *code = special[key];
    if (code) {
        *result = code.unsignedShortValue;
        return YES;
    }
    if (key.length != 1) {
        return NO;
    }
    TISInputSourceRef layout = TISCopyCurrentKeyboardLayoutInputSource();
    if (!layout) {
        return NO;
    }
    CFDataRef data = TISGetInputSourceProperty(layout, kTISPropertyUnicodeKeyLayoutData);
    const UCKeyboardLayout *table = data ? (const UCKeyboardLayout *)CFDataGetBytePtr(data) : NULL;
    BOOL found = NO;
    for (unsigned pass = 0; table && !found && pass < 2; pass++) {
        for (CGKeyCode candidate = 0; candidate < 128; candidate++) {
            UInt32 dead = 0;
            UniChar chars[4];
            UniCharCount count = 0;
            if (UCKeyTranslate(table, candidate, kUCKeyActionDown, pass ? (shiftKey >> 8) : 0,
                LMGetKbdType(), kUCKeyTranslateNoDeadKeysMask, &dead, 4, &count, chars) != noErr || count != 1) {
                continue;
            }
            NSString *translated = [NSString stringWithCharacters:chars length:count];
            if ([key caseInsensitiveCompare:translated] == NSOrderedSame) {
                *result = candidate;
                if (pass) {
                    *mods |= kCGEventFlagMaskShift;
                }
                found = YES;
                break;
            }
        }
    }
    CFRelease(layout);
    return found;
}

static BOOL MatchesFrame(NSString *target, NSArray<NSDictionary *> *windows, NSDictionary **window) {
    if (![savedTarget isEqualToString:target] || ![savedDisplays isEqualToArray:DisplaySnapshot()]) {
        return NO;
    }
    for (NSArray *display in savedDisplays) {
        if ([target isEqualToString:DisplayID([display[0] unsignedIntValue])]) {
            return YES;
        }
    }
    NSDictionary *candidate = WindowForTarget(windows, target);
    if (!candidate || !CGRectEqualToRect(savedRect, WindowBounds(candidate))) {
        return NO;
    }
    *window = candidate;
    return YES;
}

static NSDictionary *HitWindow(NSArray<NSDictionary *> *windows, CGPoint point) {
    for (NSDictionary *window in windows) {
        if ([window[(__bridge NSString *)kCGWindowAlpha] doubleValue] > 0.01 && CGRectContainsPoint(WindowBounds(window), point)) {
            return window;
        }
    }
    return nil;
}

static BOOL OnDisplay(CGPoint point) {
    for (NSArray *display in savedDisplays) {
        CGRect rect = CGRectMake([display[1] doubleValue], [display[2] doubleValue],
            [display[3] doubleValue], [display[4] doubleValue]);
        if (CGRectContainsPoint(rect, point)) {
            return YES;
        }
    }
    return NO;
}

static NSDictionary *FrontWindow(NSArray<NSDictionary *> *windows, pid_t foreground) {
    for (NSDictionary *window in windows) {
        if ([window[(__bridge NSString *)kCGWindowOwnerPID] intValue] == foreground
            && [window[(__bridge NSString *)kCGWindowLayer] intValue] == 0) {
            return window;
        }
    }
    return nil;
}

static BOOL ProtectedApplication(NSRunningApplication *app) {
    return !app || [@[@"com.apple.loginwindow", @"com.apple.SecurityAgent", @"com.apple.systempreferences"]
        containsObject:app.bundleIdentifier ?: @""];
}

static NSDictionary *Input(NSDictionary *request) {
    NSString *target = request[@"target"];
    NSDictionary *input = request[@"input"];
    NSString *kind = input[@"kind"];
    if (!ScreenAuthorized()) {
        return Failure(@"permission_denied", @"The desktop session ended or Screen Recording access was revoked.", NO);
    }
    if (!InputAuthorized()) {
        return Failure(@"permission_denied", @"The desktop session is locked or Accessibility permission is missing.", NO);
    }
    NSArray *windows = WindowInfo();
    NSDictionary *targetWindow;
    if ([request[@"revision"] unsignedLongLongValue] != revision || !windows || !MatchesFrame(target, windows, &targetWindow)) {
        return Failure(@"target_changed", @"The selected desktop target moved, closed or changed displays.", NO);
    }
    NSRunningApplication *frontmost = NSWorkspace.sharedWorkspace.frontmostApplication;
    if (ProtectedApplication(frontmost)) {
        return Failure(@"target_unsafe", @"The foreground application requires local user input.", NO);
    }

    if (input[@"x"] && input[@"y"]) {
        const double x = [input[@"x"] doubleValue];
        const double y = [input[@"y"] doubleValue];
        if (x < 0 || y < 0 || x >= savedWidth || y >= savedHeight) {
            return Failure(@"invalid_request", @"Pointer coordinates are outside the saved frame.", NO);
        }
        const CGPoint point = CGPointMake(savedRect.origin.x + (x + 0.5) * savedRect.size.width / savedWidth,
            savedRect.origin.y + (y + 0.5) * savedRect.size.height / savedHeight);
        if (!OnDisplay(point)) {
            return Failure(@"target_unsafe", @"The pointer would fall outside the available displays.", NO);
        }
        NSDictionary *hit = HitWindow(windows, point);
        if (targetWindow && (hit != targetWindow || [hit[(__bridge NSString *)kCGWindowOwnerPID] intValue] != frontmost.processIdentifier)) {
            return Failure(@"target_unsafe", @"Another window is above the target or the target lacks focus.", NO);
        }
        pid_t hitPid = [hit[(__bridge NSString *)kCGWindowOwnerPID] intValue];
        if (hitPid > 0 && ProtectedApplication([NSRunningApplication runningApplicationWithProcessIdentifier:hitPid])) {
            return Failure(@"target_unsafe", @"The pointer would hit a protected application.", NO);
        }
        if ([kind isEqualToString:@"move"]) {
            return PostMouse(kCGEventMouseMoved, point, kCGMouseButtonLeft, 0) ? Result(nil)
                : Failure(@"backend_unavailable", @"Could not create mouse event.", NO);
        }
        if ([kind isEqualToString:@"drag_begin"]) {
            if (!PostMouse(kCGEventLeftMouseDown, point, kCGMouseButtonLeft, 1)) {
                return Failure(@"backend_unavailable", @"Could not create drag event.", NO);
            }
            heldMouse = YES;
            heldPoint = point;
            heldMouseUp = kCGEventLeftMouseUp;
            heldButton = kCGMouseButtonLeft;
            return Result(nil);
        }
        if ([kind isEqualToString:@"drag_move"] && heldMouse) {
            if (!PostMouse(kCGEventLeftMouseDragged, point, kCGMouseButtonLeft, 1)) {
                return Failure(@"backend_unavailable", @"Could not continue the drag.", YES);
            }
            heldPoint = point;
            return Result(nil);
        }
        if ([kind isEqualToString:@"click"]) {
            NSString *button = input[@"button"];
            CGMouseButton quartz = kCGMouseButtonLeft;
            CGEventType down = kCGEventLeftMouseDown, up = kCGEventLeftMouseUp;
            if ([button isEqualToString:@"right"]) {
                quartz = kCGMouseButtonRight;
                down = kCGEventRightMouseDown;
                up = kCGEventRightMouseUp;
            } else if ([button isEqualToString:@"middle"]) {
                quartz = kCGMouseButtonCenter;
                down = kCGEventOtherMouseDown;
                up = kCGEventOtherMouseUp;
            }
            unsigned count = [input[@"count"] unsignedIntValue];
            if (count < 1 || count > 2) {
                return Failure(@"invalid_request", @"Invalid click count.", NO);
            }
            for (unsigned i = 1; i <= count; i++) {
                if (!PostMouse(down, point, quartz, i)) {
                    return Failure(@"backend_unavailable", @"Could not create click event.", i > 1);
                }
                heldMouse = YES;
                heldPoint = point;
                heldMouseUp = up;
                heldButton = quartz;
                if (!PostMouse(up, point, quartz, i)) {
                    return Failure(@"delivery_unknown", @"Could not confirm both click events.", YES);
                }
                heldMouse = NO;
            }
            return Result(nil);
        }
        if ([kind isEqualToString:@"scroll"]) {
            int32_t dx = [input[@"deltaX"] intValue], dy = [input[@"deltaY"] intValue];
            if (dx < -32 || dx > 32 || dy < -32 || dy > 32) {
                return Failure(@"invalid_request", @"Scroll exceeds the input limit.", NO);
            }
            CGEventRef scroll = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitLine, 2, -dy, -dx);
            if (!scroll) {
                return Failure(@"backend_unavailable", @"Could not create scroll event.", NO);
            }
            CGEventSetLocation(scroll, point);
            CGEventPost(kCGHIDEventTap, scroll);
            CFRelease(scroll);
            return Result(nil);
        }
    } else {
        NSDictionary *front = FrontWindow(windows, frontmost.processIdentifier);
        if (!front || (targetWindow && front != targetWindow)) {
            return Failure(@"target_unsafe", @"The target window lacks keyboard focus.", NO);
        }
        CGRect frontRect = WindowBounds(front);
        CGPoint center = CGPointMake(CGRectGetMidX(frontRect), CGRectGetMidY(frontRect));
        if (!targetWindow && !CGRectContainsPoint(savedRect, center)) {
            return Failure(@"target_unsafe", @"The focused window is outside the selected display.", NO);
        }
        if ([kind isEqualToString:@"type"]) {
            NSString *text = input[@"text"];
            if (!PostKey(0, 0, YES, text)) {
                return Failure(@"backend_unavailable", @"Could not create a Unicode input event.", NO);
            }
            heldKey = YES;
            heldKeyCode = 0;
            heldFlags = 0;
            heldKeyText = text;
            if (!ReleaseInput()) {
                return Failure(@"delivery_unknown", @"Could not release the Unicode input event.", YES);
            }
            return Result(nil);
        }
        if ([kind isEqualToString:@"key_press"] || [kind isEqualToString:@"key_down"]) {
            CGKeyCode code = 0;
            CGEventFlags mods = 0;
            for (NSString *modifier in input[@"modifiers"]) {
                if ([modifier isEqualToString:@"Ctrl"]) mods |= kCGEventFlagMaskControl;
                if ([modifier isEqualToString:@"Shift"]) mods |= kCGEventFlagMaskShift;
                if ([modifier isEqualToString:@"Alt"]) mods |= kCGEventFlagMaskAlternate;
                if ([modifier isEqualToString:@"Meta"]) mods |= kCGEventFlagMaskCommand;
            }
            if (!KeyCode(input[@"key"], &code, &mods)) {
                return Failure(@"capability_unavailable", @"The key is unavailable on the current macOS keyboard layout.", NO);
            }
            if (!PostKey(code, mods, YES, nil)) {
                return Failure(@"backend_unavailable", @"Could not create a keyboard event.", NO);
            }
            heldKey = YES;
            heldKeyCode = code;
            heldFlags = mods;
            heldKeyText = nil;
            if ([kind isEqualToString:@"key_press"] && !ReleaseInput()) {
                return Failure(@"delivery_unknown", @"Could not confirm release of the key.", YES);
            }
            return Result(nil);
        }
    }
    return Failure(@"invalid_request", @"Unknown macOS input operation.", NO);
}

static NSDictionary *Handle(NSDictionary *request) {
    NSString *op = request[@"op"];
    if ([op isEqualToString:@"probe"]) {
        BOOL screen = ScreenAuthorized();
        BOOL input = screen && InputAuthorized();
        BOOL sessionActive = !desktopSessionEnded;
        return Result(@{@"screen": @(screen), @"input": @(input), @"sessionActive": @(sessionActive)});
    }
    if ([op isEqualToString:@"targets"]) return Targets();
    if ([op isEqualToString:@"capture"]) return Capture(request[@"target"]);
    if ([op isEqualToString:@"input"]) return Input(request);
    if ([op isEqualToString:@"release"]) {
        return ReleaseInput() ? Result(nil) : Failure(@"delivery_unknown", @"Could not release desktop input.", YES);
    }
    return Failure(@"invalid_request", @"Unknown macOS desktop operation.", NO);
}

static BOOL ReplyToRecord(const char *line, size_t length) {
    @autoreleasepool {
        NSData *record = [NSData dataWithBytes:line length:length];
        id request = [NSJSONSerialization JSONObjectWithData:record options:0 error:NULL];
        NSDictionary *reply;
        @try {
            reply = [request isKindOfClass:NSDictionary.class] ? Handle(request)
                : Failure(@"invalid_request", @"Invalid macOS desktop record.", NO);
        } @catch (NSException *exception) {
            (void)exception;
            reply = Failure(@"delivery_unknown", @"The macOS desktop helper could not complete the request.", YES);
        }
        NSData *bytes = [NSJSONSerialization dataWithJSONObject:reply options:0 error:NULL];
        return bytes && fwrite(bytes.bytes, 1, bytes.length, stdout) == bytes.length
            && fputc('\n', stdout) != EOF && fflush(stdout) != EOF;
    }
}

static void StdinReady(CFFileDescriptorRef descriptor, CFOptionFlags callbacks, void *context) {
    (void)descriptor;
    (void)callbacks;
    *(BOOL *)context = YES;
}

static void RunRequests(CFFileDescriptorRef input, BOOL *ready) {
    char buffer[64 * 1024];
    size_t buffered = 0;
    for (;;) {
        @autoreleasepool {
            *ready = NO;
            CFFileDescriptorEnableCallBacks(input, kCFFileDescriptorReadCallBack);
            while (!*ready) {
                if (CFRunLoopRunInMode(kCFRunLoopDefaultMode, 3600, true) == kCFRunLoopRunFinished) {
                    return;
                }
            }

            // Keep request handling outside the file descriptor callback so capture can pump the main run loop.
            ssize_t count = read(STDIN_FILENO, buffer + buffered, sizeof(buffer) - buffered);
            if (count < 0 && errno == EINTR) {
                continue;
            }
            if (count <= 0) {
                return;
            }
            char *start = buffer;
            const char *end = buffer + buffered + count;
            for (;;) {
                char *newline = memchr(start, '\n', (size_t)(end - start));
                if (!newline) {
                    break;
                }
                if (!ReplyToRecord(start, (size_t)(newline - start))) {
                    return;
                }
                start = newline + 1;
            }
            buffered = (size_t)(end - start);
            if (buffered == sizeof(buffer)) {
                return;
            }
            memmove(buffer, start, buffered);
        }
    }
}

static int ServeRequests(void) {
    BOOL ready = NO;
    CFFileDescriptorContext context = {.info = &ready};
    CFFileDescriptorRef input = CFFileDescriptorCreate(kCFAllocatorDefault, STDIN_FILENO, false, StdinReady, &context);
    if (!input) {
        return 1;
    }
    CFRunLoopSourceRef source = CFFileDescriptorCreateRunLoopSource(kCFAllocatorDefault, input, 0);
    if (!source) {
        CFRelease(input);
        return 1;
    }
    CFRunLoopRef loop = CFRunLoopGetCurrent();
    CFRunLoopAddSource(loop, source, kCFRunLoopDefaultMode);

    NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
    NSNotificationCenter *center = workspace.notificationCenter;
    NSMutableArray *observers = [NSMutableArray array];
    for (NSString *name in @[NSWorkspaceSessionDidResignActiveNotification,
            NSWorkspaceScreensDidSleepNotification, NSWorkspaceWillSleepNotification]) {
        [observers addObject:[center addObserverForName:name object:workspace queue:NSOperationQueue.mainQueue
            usingBlock:^(NSNotification *notification) {
                (void)notification;
                EndDesktopSession();
            }]];
    }

    // The session can lock without sleeping the display or switching users.
    NSTimer *timer = [NSTimer scheduledTimerWithTimeInterval:0.1 repeats:YES block:^(NSTimer *unused) {
        (void)unused;
        @autoreleasepool {
            (void)DesktopActive();
        }
    }];
    RunRequests(input, &ready);
    [timer invalidate];
    for (id observer in observers) {
        [center removeObserver:observer];
    }
    CFRunLoopSourceInvalidate(source);
    CFFileDescriptorInvalidate(input);
    CFRelease(source);
    CFRelease(input);
    return ReleaseInput() ? 0 : 1;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc == 2 && strcmp(argv[1], "--request-access") == 0) {
            BOOL capture = CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess();
            BOOL trusted = AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)@{(__bridge NSString *)kAXTrustedCheckOptionPrompt: @YES});
            BOOL postEvents = CGPreflightPostEventAccess() || CGRequestPostEventAccess();
            BOOL input = trusted && postEvents;
            fprintf(stderr, "Screen Recording: %s\nAccessibility: %s\n", capture ? "granted" : "approval required", input ? "granted" : "approval required");
            return capture && input ? 0 : 1;
        }
        if (argc != 1) return 2;
        signal(SIGPIPE, SIG_IGN);
        return ServeRequests();
    }
}
