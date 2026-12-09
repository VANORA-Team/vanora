#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Availability.h>
#import <Carbon/Carbon.h>
#import <CoreFoundation/CFFileDescriptor.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <dispatch/dispatch.h>

#include <errno.h>
#include <math.h>
#include <poll.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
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
static NSRunningApplication *heldKeyApplication;
static CGKeyCode heldKeyCode;
static CGEventFlags heldFlags;
static NSString *heldKeyText;

static BOOL desktopSessionEnded;
static BOOL screenAccessLost;
static BOOL inputPreviouslyAuthorized;
static BOOL inputAccessLost;

@interface VanoraAXElement : NSObject
@property(nonatomic, strong) id object;
@property(nonatomic, copy) NSString *role;
@property(nonatomic, copy) NSString *label;
@property(nonatomic) CGRect bounds;
@end
@implementation VanoraAXElement
@end

@interface VanoraAXSnapshot : NSObject
@property(nonatomic, copy) NSString *target;
@property(nonatomic, copy) NSString *windowId;
@property(nonatomic, strong) id root;
@property(nonatomic, copy) NSArray *displays;
@property(nonatomic) CGRect windowBounds;
@property(nonatomic) NSTimeInterval observedAt;
@property(nonatomic, copy) NSDictionary<NSNumber *, VanoraAXElement *> *elements;
@end
@implementation VanoraAXSnapshot
@end

static VanoraAXSnapshot *accessibilitySnapshot;

static BOOL ReleaseInput(void);
static void CloseNative(void);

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
    accessibilitySnapshot = nil;
    (void)ReleaseInput();
}

static void EndDesktopSession(void) {
    if (!desktopSessionEnded) {
        desktopSessionEnded = YES;
        CloseNative();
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
    NSArray<NSString *> *parts = [target componentsSeparatedByString:@":"];
    if (parts.count != 4 || ![parts[0] isEqualToString:@"window"]) return nil;
    long long requested = [parts[1] longLongValue];
    if (requested <= 0 || requested > UINT32_MAX) return nil;
    for (NSDictionary *window in windows) {
        CGWindowID windowId = [window[(__bridge NSString *)kCGWindowNumber] unsignedIntValue];
        if (windowId != (CGWindowID)requested) continue;
        pid_t pid = [window[(__bridge NSString *)kCGWindowOwnerPID] intValue];
        if ([target isEqualToString:WindowID(windowId, pid)]) {
            return window;
        }
    }
    return nil;
}

static NSNumber *WindowPresent(NSString *target) {
    // The on-screen list used for capture also omits minimized windows and other Spaces.
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionAll, kCGNullWindowID));
    return windows ? @(WindowForTarget(windows, target) != nil) : nil;
}

static NSString *DisplayID(CGDirectDisplayID display) {
    return [NSString stringWithFormat:@"display:%u", display];
}

static NSNumber *DisplayPresent(NSString *target) {
    // Sleeping and mirrored displays can remain connected without appearing in the active list.
    CGDirectDisplayID displays[64];
    const uint32_t capacity = sizeof(displays) / sizeof(displays[0]);
    uint32_t count = 0;
    if (CGGetOnlineDisplayList(capacity, displays, &count) != kCGErrorSuccess) return nil;
    for (uint32_t i = 0; i < count; i++) {
        if ([target isEqualToString:DisplayID(displays[i])]) return @YES;
    }
    // A full buffer may omit other connected displays.
    return count < capacity ? @NO : nil;
}

static CGRect DisplayBoundsInSnapshot(NSArray *displays, NSString *target) {
    for (NSArray *display in displays) {
        if ([target isEqualToString:DisplayID([display[0] unsignedIntValue])]) {
            return CGRectMake([display[1] doubleValue], [display[2] doubleValue],
                [display[3] doubleValue], [display[4] doubleValue]);
        }
    }
    return CGRectNull;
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

static NSData *EncodePNG(CGImageRef image) {
    NSMutableData *data = [NSMutableData data];
    CGImageDestinationRef destination = CGImageDestinationCreateWithData(
        (__bridge CFMutableDataRef)data, CFSTR("public.png"), 1, NULL);
    if (!destination) return nil;
    CGImageDestinationAddImage(destination, image, NULL);
    BOOL written = CGImageDestinationFinalize(destination);
    CFRelease(destination);
    return written && data.length <= 20 * 1024 * 1024 ? data : nil;
}

static BOOL NativePickerAvailable(void) {
    return NSClassFromString(@"SCContentSharingPicker") != Nil;
}

static BOOL DesktopClientClosed(void) {
    struct pollfd input = {.fd = STDIN_FILENO, .events = POLLIN};
    return poll(&input, 1, 0) > 0 && (input.revents & (POLLHUP | POLLERR | POLLNVAL));
}

static NSNumber *NativeWindowPresent(CGWindowID windowID, pid_t ownerPID, NSDate *ownerLaunch) {
    // Quartz expects raw window IDs in this array. The query also describes offscreen windows.
    const void *windowValue = (const void *)(uintptr_t)windowID;
    CFArrayRef ids = CFArrayCreate(kCFAllocatorDefault, &windowValue, 1, NULL);
    if (!ids) return nil;
    NSArray<NSDictionary *> *descriptions = CFBridgingRelease(CGWindowListCreateDescriptionFromArray(ids));
    CFRelease(ids);
    if (!descriptions) return nil;
    if (descriptions.count == 0) return @NO;
    if (descriptions.count != 1) return nil;

    NSDictionary *description = descriptions.firstObject;
    NSNumber *number = description[(__bridge NSString *)kCGWindowNumber];
    NSNumber *owner = description[(__bridge NSString *)kCGWindowOwnerPID];
    if (![number isKindOfClass:NSNumber.class] || ![owner isKindOfClass:NSNumber.class]
        || number.unsignedIntValue != windowID || owner.intValue <= 0) {
        return nil;
    }
    if (owner.intValue != ownerPID) return @NO;

    NSRunningApplication *running = [NSRunningApplication runningApplicationWithProcessIdentifier:ownerPID];
    NSDate *launch = running.launchDate;
    return launch ? @([launch isEqualToDate:ownerLaunch]) : nil;
}

static void StopNativeStream(SCStream *stream) {
    [stream stopCaptureWithCompletionHandler:^(NSError *error) { (void)error; }];
}

@interface VanoraNativeSelection : NSObject <SCContentSharingPickerObserver, SCStreamDelegate, SCStreamOutput>
@property(atomic, strong) SCStream *stream;
@property(nonatomic, readonly) BOOL active;
@property(nonatomic, readonly) BOOL revoked;
@property(nonatomic, readonly) NSDictionary *failure;
@property(nonatomic, readonly) id frame;
- (void)present;
- (void)stop;
- (BOOL)validateSource;
@end

@implementation VanoraNativeSelection {
    SCContentSharingPicker *_picker;
    SCContentFilter *_filter;
    CGWindowID _sourceWindow;
    pid_t _sourceOwner;
    NSDate *_sourceOwnerLaunch;
    NSString *_sourceDisplay;
    BOOL _started;
    // The delegate can revoke a stream during a main-thread PNG encode.
    atomic_bool _revoked;
}

- (instancetype)init {
    if ((self = [super init])) {
        atomic_init(&_revoked, false);
    }
    return self;
}

- (BOOL)revoked {
    return atomic_load(&_revoked);
}

- (BOOL)active {
    return _started && !self.revoked;
}

- (BOOL)validateSource {
    if (!self.active) return NO;
    NSNumber *present = nil;
    if (_sourceOwnerLaunch) {
        present = NativeWindowPresent(_sourceWindow, _sourceOwner, _sourceOwnerLaunch);
    } else if (_sourceDisplay) {
        present = DisplayPresent(_sourceDisplay);
    }
    // A failed metadata query is inconclusive. The stream still reports its own termination.
    if (present && !present.boolValue) [self stop];
    return self.active;
}

- (void)present {
    (void)NSApplication.sharedApplication;
    _picker = [SCContentSharingPicker sharedPicker];
    SCContentSharingPickerConfiguration *configuration = [_picker defaultConfiguration];
    configuration.allowedPickerModes = SCContentSharingPickerModeSingleWindow | SCContentSharingPickerModeSingleDisplay;
    configuration.allowsChangingSelectedContent = NO;
    _picker.defaultConfiguration = configuration;
    _picker.maximumStreamCount = @1;
    [_picker addObserver:self];
    _picker.active = YES;
    [_picker present];
}

- (void)stop {
    atomic_store(&_revoked, true);
    _started = NO;
    _frame = nil;
    _filter = nil;
    _sourceOwnerLaunch = nil;
    _sourceDisplay = nil;
    SCStream *stream = self.stream;
    self.stream = nil;
    if (_picker) {
        [_picker removeObserver:self];
        _picker.active = NO;
        _picker = nil;
    }
    StopNativeStream(stream);
}

- (void)failWithCode:(NSString *)code message:(NSString *)message {
    if (self.revoked) return;
    _failure = Failure(code, message, NO);
    [self stop];
}

- (void)startWithFilter:(SCContentFilter *)filter {
    if (self.revoked || self.stream) return;
    if (!filter || (filter.style != SCShareableContentStyleWindow && filter.style != SCShareableContentStyleDisplay)) {
        [self failWithCode:@"capability_unavailable" message:@"Choose one window or display in the macOS sharing picker."];
        return;
    }
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 150200
    if (@available(macOS 15.2, *)) {
        // Bind only a source whose identity is visible before media capture starts.
        if (filter.style == SCShareableContentStyleWindow) {
            NSArray<SCWindow *> *windows = filter.includedWindows;
            SCWindow *window = windows.count == 1 ? windows.firstObject : nil;
            CGWindowID windowID = window.windowID;
            pid_t owner = window.owningApplication.processID;
            if (windowID != kCGNullWindowID && owner > 0) {
                NSRunningApplication *running = [NSRunningApplication runningApplicationWithProcessIdentifier:owner];
                NSDate *launch = running.launchDate;
                if (launch && NativeWindowPresent(windowID, owner, launch).boolValue) {
                    _sourceWindow = windowID;
                    _sourceOwner = owner;
                    _sourceOwnerLaunch = launch;
                }
            }
        } else {
            NSArray<SCDisplay *> *displays = filter.includedDisplays;
            SCDisplay *display = displays.count == 1 ? displays.firstObject : nil;
            if (display && display.displayID != kCGNullDirectDisplay) {
                NSString *identifier = DisplayID(display.displayID);
                if (DisplayPresent(identifier).boolValue) _sourceDisplay = identifier;
            }
        }
    }
#endif
    const CGRect content = filter.contentRect;
    const double scale = filter.pointPixelScale;
    const double width = content.size.width * scale;
    const double height = content.size.height * scale;
    if (!isfinite(width) || !isfinite(height) || width < 1 || height < 1 || !(scale > 0)) {
        [self failWithCode:@"backend_unavailable" message:@"The selected source has no usable capture size."];
        return;
    }
    const double fit = MIN(1.0, MIN(2048 / width, 2048 / height));
    SCStreamConfiguration *configuration = [SCStreamConfiguration new];
    configuration.width = (NSUInteger)MAX(1.0, floor(width * fit));
    configuration.height = (NSUInteger)MAX(1.0, floor(height * fit));
    configuration.pixelFormat = kCVPixelFormatType_32BGRA;
    configuration.minimumFrameInterval = CMTimeMake(1, 2);
    // Retaining the most recent buffer must leave room for later frames.
    configuration.queueDepth = 3;
    configuration.showsCursor = NO;
    configuration.capturesAudio = NO;
    _filter = filter;
    SCStream *stream = [[SCStream alloc] initWithFilter:_filter configuration:configuration delegate:self];
    self.stream = stream;
    if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:dispatch_get_main_queue() error:NULL]) {
        [self failWithCode:@"backend_unavailable" message:@"Could not attach screen output to the selected macOS source."];
        return;
    }
    __weak VanoraNativeSelection *weakSelection = self;
    [stream startCaptureWithCompletionHandler:^(NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            VanoraNativeSelection *selection = weakSelection;
            if (!selection || selection.revoked || selection.stream != stream) {
                // The start may complete after close attempted to stop a still-starting stream.
                if (!error) StopNativeStream(stream);
                return;
            }
            if (error) {
                [selection failWithCode:@"backend_unavailable" message:@"macOS could not start sharing the selected source."];
            } else {
                selection->_started = YES;
            }
        });
    }];
}

- (void)revokeStream:(SCStream *)stream {
    if (!stream || stream != self.stream || atomic_exchange(&_revoked, true)) return;
    dispatch_async(dispatch_get_main_queue(), ^{ [self stop]; });
}

- (void)contentSharingPicker:(SCContentSharingPicker *)picker didUpdateWithFilter:(SCContentFilter *)filter
    forStream:(SCStream *)stream {
    if (stream) {
        // The OS can apply an updated filter before the callback. End the original grant.
        [self revokeStream:stream];
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        if (picker == self->_picker) [self startWithFilter:filter];
    });
}

- (void)contentSharingPicker:(SCContentSharingPicker *)picker didCancelForStream:(SCStream *)stream {
    if (stream) return;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (picker == self->_picker && !self.stream) {
            [self failWithCode:@"cancelled" message:@"The user canceled the macOS sharing picker."];
        }
    });
}

- (void)contentSharingPickerStartDidFailWithError:(NSError *)error {
    (void)error;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!self.stream) {
            [self failWithCode:@"backend_unavailable" message:@"macOS could not present the sharing picker."];
        }
    });
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)error;
    [self revokeStream:stream];
}

- (void)userDidStopStream:(SCStream *)stream API_AVAILABLE(macos(14.4)) {
    [self revokeStream:stream];
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    if (!stream || stream != self.stream || self.revoked || type != SCStreamOutputTypeScreen) return;
    NSArray<NSDictionary *> *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSNumber *status = attachments.firstObject[SCStreamFrameInfoStatus];
    if (![status isKindOfClass:NSNumber.class]) {
        _frame = nil;
        return;
    }
    switch ([status integerValue]) {
        case SCFrameStatusStopped:
            [self revokeStream:stream];
            return;
        case SCFrameStatusBlank:
        case SCFrameStatusSuspended:
            _frame = nil;
            return;
        case SCFrameStatusComplete:
        case SCFrameStatusStarted:
            break;
        case SCFrameStatusIdle:
            return;
        default:
            _frame = nil;
            return;
    }
    CVPixelBufferRef buffer = CMSampleBufferGetImageBuffer(sample);
    // A static source may send its first usable image with Started, then only Idle.
    if (buffer && CMSampleBufferDataIsReady(sample) && CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_32BGRA
        && CVPixelBufferGetWidth(buffer) > 0 && CVPixelBufferGetWidth(buffer) <= 2048
        && CVPixelBufferGetHeight(buffer) > 0 && CVPixelBufferGetHeight(buffer) <= 2048) {
        _frame = (__bridge id)buffer;
    } else {
        _frame = nil;
    }
}
@end

static BOOL nativeSelectionAttempted;
static VanoraNativeSelection *nativeSelection;

static void CloseNative(void) {
    VanoraNativeSelection *selection = nativeSelection;
    nativeSelection = nil;
    [selection stop];
}

static NSDictionary *SelectNative(void) {
    if (!NativePickerAvailable()) {
        return Failure(@"capability_unavailable", @"The macOS sharing picker is unavailable.", NO);
    }
    if (nativeSelectionAttempted || !DesktopActive()) {
        return Failure(@"backend_unavailable", @"Open a new helper in an unlocked macOS desktop to select a source.", NO);
    }
    nativeSelectionAttempted = YES;
    VanoraNativeSelection *selection = [VanoraNativeSelection new];
    nativeSelection = selection;
    NSDictionary *failure = nil;
    BOOL opened = NO;
    @try {
        const NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + 85;
        [selection present];
        while ((!selection.active || !selection.frame) && !selection.revoked && DesktopActive() && !DesktopClientClosed()
            && NSProcessInfo.processInfo.systemUptime < deadline) {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.02, true);
        }
        if (selection.frame && DesktopActive() && !DesktopClientClosed()
            && NSProcessInfo.processInfo.systemUptime < deadline && [selection validateSource]) {
            NSDictionary *reply = Result(nil);
            opened = YES;
            return reply;
        }
        failure = selection.failure;
        if (!failure && selection.active && NSProcessInfo.processInfo.systemUptime >= deadline) {
            failure = Failure(@"backend_unavailable", @"The selected macOS source did not provide an initial frame.", NO);
        }
    } @finally {
        if (!opened) CloseNative();
    }
    return failure ?: Failure(@"cancelled", @"The macOS sharing selection ended before capture started.", NO);
}

static NSDictionary *CaptureNative(void) {
    VanoraNativeSelection *selection = nativeSelection;
    const NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + 5;
    if (!selection.frame && [selection validateSource]) {
        while (selection.active && !selection.frame && DesktopActive() && !DesktopClientClosed()
            && NSProcessInfo.processInfo.systemUptime < deadline) {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.02, true);
        }
    }
    if (!DesktopActive() || DesktopClientClosed() || ![selection validateSource]) {
        CloseNative();
        return Failure(@"session_closed", @"The macOS sharing session ended.", NO);
    }
    __attribute__((objc_precise_lifetime)) id frame = selection.frame;
    CVPixelBufferRef buffer = (__bridge CVPixelBufferRef)frame;
    CGImageRef image = NULL;
    if (!buffer || VTCreateCGImageFromCVPixelBuffer(buffer, NULL, &image) != noErr || !image) {
        if (image) CFRelease(image);
        return Failure(@"capture_unavailable", @"The selected macOS source did not provide a complete frame.", NO);
    }
    size_t width = CGImageGetWidth(image), height = CGImageGetHeight(image);
    NSData *png = EncodePNG(image);
    CFRelease(image);
    NSString *encoded = [png base64EncodedStringWithOptions:0];
    if (!selection.active || !DesktopActive() || DesktopClientClosed()) {
        CloseNative();
        return Failure(@"session_closed", @"The macOS sharing session ended.", NO);
    }
    if (!encoded) return Failure(@"capture_unavailable", @"Could not encode the selected macOS source.", NO);
    return Result(@{@"png": encoded, @"x": @0, @"y": @0,
        @"width": @(width), @"height": @(height), @"revision": @(++revision)});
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
                png = EncodePNG(image);
            }
            dispatch_semaphore_signal(done);
        }];
    if (!WaitForCapture(done, 6)) {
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
    // The frame origin must come from the same layout used to validate later input.
    NSArray *displays = DisplaySnapshot();
    if (!displays) {
        return Failure(@"capture_unavailable", @"Core Graphics could not read the current display layout.", NO);
    }
    SCContentFilter *filter;
    CGRect rect = CGRectNull;
    BOOL windowCapture = NO;
    for (SCDisplay *display in content.displays) {
        if ([target isEqualToString:DisplayID(display.displayID)]) {
            filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            rect = DisplayBoundsInSnapshot(displays, target);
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
    NSData *png = ScreenshotPNG(filter, rect);
    if (!ScreenAuthorized()) {
        return Failure(@"permission_denied", @"Screen Recording or the desktop session ended while capturing.", NO);
    }
    if (![displays isEqualToArray:DisplaySnapshot()]) {
        return Failure(@"target_changed", @"The display layout changed while taking the screenshot.", NO);
    }
    // A window can move during the asynchronous capture without changing the display layout.
    if (windowCapture) {
        NSDictionary *window = WindowForTarget(WindowInfo(), target);
        if (!CGRectEqualToRect(rect, WindowBounds(window))) {
            return Failure(@"target_changed", @"The selected window moved, changed size, or closed during capture.", NO);
        }
    }
    if (!png) {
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
        accessibilitySnapshot = nil;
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

static BOOL PostKey(pid_t pid, CGKeyCode code, CGEventFlags flags, BOOL down, NSString *text) {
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
    CGEventPostToPid(pid, event);
    CFRelease(event);
    return YES;
}

static BOOL ReleaseInput(void) {
    if ((heldMouse || heldKeyApplication) && !CGPreflightPostEventAccess()) {
        return NO;
    }
    if (heldMouse && PostMouse(heldMouseUp, heldPoint, heldButton, 0)) {
        heldMouse = NO;
    }
    if (heldKeyApplication) {
        pid_t pid = heldKeyApplication.processIdentifier;
        NSRunningApplication *running = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
        // A late release belongs to the application that received the press.
        if (heldKeyApplication.terminated || ![heldKeyApplication isEqual:running]
            || PostKey(pid, heldKeyCode, heldFlags, NO, heldKeyText)) {
            heldKeyApplication = nil;
            heldKeyText = nil;
        }
    }
    return !heldMouse && !heldKeyApplication;
}

static BOOL KeyCode(NSString *key, CGKeyCode *result, CGEventFlags *mods, BOOL pasteShortcut) {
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
    // A layout can change its mapping when Command is held.
    const unsigned passes = pasteShortcut ? 1 : 2;
    for (unsigned pass = 0; table && !found && pass < passes; pass++) {
        const UInt32 modifiers = pasteShortcut ? (cmdKey >> 8) : pass ? (shiftKey >> 8) : 0;
        for (CGKeyCode candidate = 0; candidate < 128; candidate++) {
            UInt32 dead = 0;
            UniChar chars[4];
            UniCharCount count = 0;
            if (UCKeyTranslate(table, candidate, kUCKeyActionDown, modifiers,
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

static BOOL ProtectedApplication(NSRunningApplication *app) {
    return !app || [@[@"com.apple.loginwindow", @"com.apple.SecurityAgent", @"com.apple.systempreferences"]
        containsObject:app.bundleIdentifier ?: @""];
}

static const NSUInteger AXNodeLimit = 128;
static const NSUInteger AXDepthLimit = 12;
static const CFIndex AXChildLimit = 32;
static const CFIndex AXWindowLimit = 64;
static const NSUInteger AXActionLimit = 16;
static const NSTimeInterval AXActionLifetime = 60.0;

static BOOL AXTimeRemaining(NSTimeInterval deadline) {
    return NSProcessInfo.processInfo.systemUptime < deadline;
}

static id AXRead(AXUIElementRef element, CFStringRef attribute, NSTimeInterval deadline) {
    if (!element || !AXTimeRemaining(deadline)) return nil;
    CFTypeRef value = NULL;
    AXError error = AXUIElementCopyAttributeValue(element, attribute, &value);
    id object = CFBridgingRelease(value);
    return error == kAXErrorSuccess ? object : nil;
}

static NSArray *AXReadAttributes(AXUIElementRef element, NSArray *attributes, NSTimeInterval deadline) {
    if (!element || !AXTimeRemaining(deadline)) return nil;
    CFArrayRef values = NULL;
    AXError error = AXUIElementCopyMultipleAttributeValues(element, (__bridge CFArrayRef)attributes, 0, &values);
    NSArray *objects = CFBridgingRelease(values);
    return error == kAXErrorSuccess && objects.count == attributes.count ? objects : nil;
}

static AXUIElementRef AXElement(id object) {
    return object && CFGetTypeID((__bridge CFTypeRef)object) == AXUIElementGetTypeID()
        ? (__bridge AXUIElementRef)object : NULL;
}

static NSString *AXString(id object) {
    return object && CFGetTypeID((__bridge CFTypeRef)object) == CFStringGetTypeID() ? object : nil;
}

static BOOL AXSubroleIsReadable(id value) {
    if (!value || CFGetTypeID((__bridge CFTypeRef)value) != AXValueGetTypeID()) return YES;
    AXError error;
    return AXValueGetValue((__bridge AXValueRef)value, kAXValueAXErrorType, &error)
        && (error == kAXErrorAttributeUnsupported || error == kAXErrorNoValue);
}

static CGRect AXBounds(id position, id size) {
    if (!position || CFGetTypeID((__bridge CFTypeRef)position) != AXValueGetTypeID()
        || !size || CFGetTypeID((__bridge CFTypeRef)size) != AXValueGetTypeID()) return CGRectNull;
    CGPoint origin;
    CGSize dimensions;
    if (!AXValueGetValue((__bridge AXValueRef)position, kAXValueCGPointType, &origin)
        || !AXValueGetValue((__bridge AXValueRef)size, kAXValueCGSizeType, &dimensions)
        || !isfinite(origin.x) || !isfinite(origin.y) || !isfinite(dimensions.width)
        || !isfinite(dimensions.height) || dimensions.width <= 0 || dimensions.height <= 0) return CGRectNull;
    return (CGRect){origin, dimensions};
}

static BOOL AXHasOwner(AXUIElementRef element, pid_t owner) {
    pid_t pid = 0;
    return element && AXUIElementGetPid(element, &pid) == kAXErrorSuccess && pid == owner;
}

// Core Graphics and Accessibility both describe visible bounds in global, top-left screen coordinates.
static NSDictionary *UniqueGraphicsWindow(NSArray<NSDictionary *> *windows, pid_t pid, NSString *title, CGRect bounds) {
    if (!title.length || CGRectIsEmpty(bounds)) return nil;
    NSDictionary *match = nil;
    for (NSDictionary *window in windows) {
        if ([window[(__bridge NSString *)kCGWindowOwnerPID] intValue] == pid
            && [window[(__bridge NSString *)kCGWindowLayer] intValue] == 0
            && [window[(__bridge NSString *)kCGWindowAlpha] doubleValue] > 0.01
            && CGRectEqualToRect(bounds, WindowBounds(window))) {
            NSString *candidateTitle = window[(__bridge NSString *)kCGWindowName];
            if (!candidateTitle.length) return nil;
            if (![title isEqualToString:candidateTitle]) continue;
            if (match) return nil;
            match = window;
        }
    }
    return match;
}

static NSArray *AXWindowAttributes(AXUIElementRef window, NSTimeInterval deadline) {
    return AXReadAttributes(window, @[(__bridge NSString *)kAXRoleAttribute, (__bridge NSString *)kAXTitleAttribute,
        (__bridge NSString *)kAXPositionAttribute, (__bridge NSString *)kAXSizeAttribute], deadline);
}

static id AXWindowForGraphicsWindow(AXUIElementRef app, NSDictionary *window, NSArray<NSDictionary *> *windows,
    pid_t pid, NSTimeInterval deadline) {
    NSString *title = window[(__bridge NSString *)kCGWindowName];
    CGRect bounds = WindowBounds(window);
    if (!app || !window || UniqueGraphicsWindow(windows, pid, title, bounds) != window || !AXTimeRemaining(deadline)) return nil;
    CFArrayRef elements = NULL;
    AXError error = AXUIElementCopyAttributeValues(app, kAXWindowsAttribute, 0, AXWindowLimit + 1, &elements);
    NSArray *candidates = CFBridgingRelease(elements);
    if (error != kAXErrorSuccess || candidates.count > (NSUInteger)AXWindowLimit) return nil;

    // Public AX does not expose a Core Graphics window number. Require a unique match in both lists.
    id match = nil;
    for (id candidate in candidates) {
        AXUIElementRef element = AXElement(candidate);
        if (!AXHasOwner(element, pid)) continue;
        NSArray *attributes = AXWindowAttributes(element, deadline);
        NSString *role = AXString(attributes[0]);
        if (!role) return nil;
        if (![role isEqualToString:(__bridge NSString *)kAXWindowRole]) continue;
        NSString *candidateTitle = AXString(attributes[1]);
        if (candidateTitle && ![candidateTitle isEqualToString:title]) continue;
        CGRect candidateBounds = AXBounds(attributes[2], attributes[3]);
        if (CGRectIsNull(candidateBounds)) return nil;
        if (CGRectEqualToRect(bounds, candidateBounds)) {
            if (!candidateTitle.length) return nil;
            if (match) return nil;
            match = candidate;
        }
    }
    return match;
}

static NSString *AXOutputString(id object) {
    NSString *text = AXString(object);
    if (text.length > 256) {
        NSUInteger end = 256;
        if (CFStringIsSurrogateHighCharacter([text characterAtIndex:end - 1])) end--;
        text = [text substringToIndex:end];
    }
    NSArray *parts = [text componentsSeparatedByCharactersInSet:NSCharacterSet.controlCharacterSet];
    NSString *clean = [[parts componentsJoinedByString:@" "]
        stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    return clean.length ? clean : nil;
}

static BOOL AXPressRole(NSString *role, NSString *subrole) {
    if (subrole.length) return NO;
    return [role isEqualToString:(__bridge NSString *)kAXButtonRole]
        || [role isEqualToString:(__bridge NSString *)kAXCheckBoxRole]
        || [role isEqualToString:(__bridge NSString *)kAXRadioButtonRole];
}

static NSString *AXLabel(AXUIElementRef element, NSString *role, NSTimeInterval deadline) {
    NSString *label = AXOutputString(AXRead(element, kAXTitleAttribute, deadline));
    if (!label && [@[(__bridge NSString *)kAXButtonRole, NSAccessibilityLinkRole,
            (__bridge NSString *)kAXImageRole] containsObject:role]) {
        label = AXOutputString(AXRead(element, kAXDescriptionAttribute, deadline));
    }
    return label;
}

static BOOL AXSupportsPress(AXUIElementRef element, NSTimeInterval deadline) {
    if (!AXTimeRemaining(deadline)) return NO;
    CFArrayRef actions = NULL;
    AXError error = AXUIElementCopyActionNames(element, &actions);
    NSArray *names = CFBridgingRelease(actions);
    return error == kAXErrorSuccess && [names containsObject:(__bridge NSString *)kAXPressAction];
}

static BOOL AXHitsElement(AXUIElementRef system, AXUIElementRef element, CGRect bounds,
    NSArray<NSDictionary *> *windows, NSDictionary *window, NSTimeInterval deadline) {
    CGPoint center = CGPointMake(CGRectGetMidX(bounds), CGRectGetMidY(bounds));
    if (!AXTimeRemaining(deadline) || !element || HitWindow(windows, center) != window) return NO;
    for (NSDictionary *other in windows) {
        if (other == window) break;
        if ([other[(__bridge NSString *)kCGWindowAlpha] doubleValue] > 0.01
            && CGRectIntersectsRect(WindowBounds(other), bounds)) return NO;
    }
    AXUIElementRef hit = NULL;
    AXError error = AXUIElementCopyElementAtPosition(system, (float)center.x, (float)center.y, &hit);
    BOOL matches = error == kAXErrorSuccess && hit && CFEqual(hit, element);
    if (hit) CFRelease(hit);
    return matches;
}

static BOOL AXWindowFocused(AXUIElementRef app, AXUIElementRef window, pid_t pid, NSTimeInterval deadline) {
    __attribute__((objc_precise_lifetime)) id focused = AXRead(app, kAXFocusedWindowAttribute, deadline);
    AXUIElementRef focusedWindow = AXElement(focused);
    NSRunningApplication *foreground = NSWorkspace.sharedWorkspace.frontmostApplication;
    return focusedWindow && CFEqual(window, focusedWindow) && foreground.processIdentifier == pid
        && !ProtectedApplication(foreground);
}

static BOOL AXElementOnDisplay(CGRect bounds, NSArray *displays) {
    for (NSArray *display in displays) {
        CGRect rect = CGRectMake([display[1] doubleValue], [display[2] doubleValue],
            [display[3] doubleValue], [display[4] doubleValue]);
        if (CGRectContainsRect(rect, bounds)) return YES;
    }
    return NO;
}

static id AXSystemWithTimeout(void) {
    AXUIElementRef system = AXUIElementCreateSystemWide();
    id object = CFBridgingRelease(system);
    if (!system || AXUIElementSetMessagingTimeout(system, 0.12f) != kAXErrorSuccess) return nil;
    return object;
}

static NSArray *AXChildElements(AXUIElementRef element, NSTimeInterval deadline, BOOL *truncated) {
    for (NSString *attribute in @[(__bridge NSString *)kAXVisibleChildrenAttribute, (__bridge NSString *)kAXChildrenAttribute]) {
        if (!AXTimeRemaining(deadline)) break;
        CFArrayRef children = NULL;
        AXError error = AXUIElementCopyAttributeValues(element, (__bridge CFStringRef)attribute,
            0, AXChildLimit + 1, &children);
        NSArray *objects = CFBridgingRelease(children);
        if (error == kAXErrorSuccess) {
            if (objects.count <= (NSUInteger)AXChildLimit) return objects;
            *truncated = YES;
            return [objects subarrayWithRange:NSMakeRange(0, AXChildLimit)];
        }
        if (error == kAXErrorCannotComplete) {
            *truncated = YES;
            return nil;
        }
    }
    if (!AXTimeRemaining(deadline)) *truncated = YES;
    return nil;
}

static void CollectAXNodes(id object, AXUIElementRef root, pid_t pid, CGRect visible, NSUInteger depth,
    NSTimeInterval deadline, NSMutableSet *visited, NSMutableArray *nodes, BOOL *truncated,
    NSMutableDictionary<NSNumber *, VanoraAXElement *> *candidates) {
    if (visited.count >= AXNodeLimit || depth > AXDepthLimit || !AXTimeRemaining(deadline)) {
        *truncated = YES;
        return;
    }
    AXUIElementRef element = AXElement(object);
    if (!AXHasOwner(element, pid) || [visited containsObject:object]) return;
    [visited addObject:object];

    NSArray *attributes = AXReadAttributes(element, @[(__bridge NSString *)kAXRoleAttribute,
        (__bridge NSString *)kAXSubroleAttribute, (__bridge NSString *)kAXPositionAttribute,
        (__bridge NSString *)kAXSizeAttribute, (__bridge NSString *)kAXWindowAttribute], deadline);
    if (!attributes || !AXSubroleIsReadable(attributes[1])) {
        *truncated = YES;
        return;
    }
    NSString *role = AXString(attributes[0]);
    NSString *subrole = AXString(attributes[1]);
    if (!role.length || [role isEqualToString:(__bridge NSString *)kAXSecureTextFieldSubrole]
        || [subrole isEqualToString:(__bridge NSString *)kAXSecureTextFieldSubrole]) return;
    AXUIElementRef window = AXElement(attributes[4]);
    if (depth != 0 && (!window || !CFEqual(window, root))) return;

    CGRect bounds = AXBounds(attributes[2], attributes[3]);
    CGRect clipped = CGRectIntersection(bounds, visible);
    if (CGRectIsEmpty(clipped)) return;

    NSString *safeRole = AXOutputString(role);
    if (!safeRole) return;
    NSMutableDictionary *node = [@{@"depth": @(depth), @"role": safeRole} mutableCopy];
    if (CGRectEqualToRect(bounds, clipped)) {
        NSString *label = AXLabel(element, role, deadline);
        if (label) node[@"label"] = label;
        Boolean writable = true;
        if ([role isEqualToString:(__bridge NSString *)kAXStaticTextRole] && AXTimeRemaining(deadline)
            && AXUIElementIsAttributeSettable(element, kAXValueAttribute, &writable) == kAXErrorSuccess && !writable) {
            NSString *text = AXOutputString(AXRead(element, kAXValueAttribute, deadline));
            if (text) node[@"text"] = text;
        }
        if (candidates && candidates.count < AXActionLimit && depth > 0 && AXPressRole(role, subrole)
            && AXRead(element, kAXEnabledAttribute, deadline) == (__bridge id)kCFBooleanTrue
            && AXSupportsPress(element, deadline)) {
            VanoraAXElement *candidate = [VanoraAXElement new];
            candidate.object = object;
            candidate.role = role;
            candidate.label = label;
            candidate.bounds = bounds;
            candidates[@(nodes.count)] = candidate;
        }
    }
    [nodes addObject:node];
    for (id child in AXChildElements(element, deadline, truncated)) {
        if (visited.count >= AXNodeLimit || depth >= AXDepthLimit || !AXTimeRemaining(deadline)) {
            *truncated = YES;
            break;
        }
        CollectAXNodes(child, root, pid, clipped, depth + 1, deadline, visited, nodes, truncated, candidates);
    }
}

static NSDictionary *ReadAccessibility(NSString *target, BOOL interactive) {
    accessibilitySnapshot = nil;
    if (!ScreenAuthorized() || !AXIsProcessTrusted()) {
        return Failure(@"permission_denied", @"An active desktop with Screen Recording and Accessibility access is required.", NO);
    }
    __attribute__((objc_precise_lifetime)) id systemObject = AXSystemWithTimeout();
    AXUIElementRef system = AXElement(systemObject);
    if (!system) {
        return Failure(@"capability_unavailable", @"Accessibility messaging could not be bounded.", NO);
    }

    const NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + 2.2;
    NSArray *displays = DisplaySnapshot();
    CGRect displayBounds = DisplayBoundsInSnapshot(displays, target);
    BOOL displayRead = !CGRectIsEmpty(displayBounds);
    NSArray<NSDictionary *> *windows = WindowInfo();
    NSDictionary *window = displayRead ? nil : WindowForTarget(windows, target);
    if (!displays || !windows || (!displayRead && !window)) {
        return Failure(@"target_changed", @"The selected desktop source is unavailable.", NO);
    }

    NSRunningApplication *owner = displayRead ? NSWorkspace.sharedWorkspace.frontmostApplication
        : [NSRunningApplication runningApplicationWithProcessIdentifier:[window[(__bridge NSString *)kCGWindowOwnerPID] intValue]];
    if (ProtectedApplication(owner)) {
        return Failure(@"target_unsafe", @"Accessibility data cannot be read from this application.", NO);
    }

    pid_t pid = owner.processIdentifier;
    __attribute__((objc_precise_lifetime)) id application = CFBridgingRelease(AXUIElementCreateApplication(pid));
    AXUIElementRef app = AXElement(application);
    __attribute__((objc_precise_lifetime)) id focused = nil;
    if (displayRead) {
        focused = AXRead(app, kAXFocusedWindowAttribute, deadline);
        AXUIElementRef element = AXElement(focused);
        NSArray *attributes = AXWindowAttributes(element, deadline);
        if (attributes && AXHasOwner(element, pid) && [AXString(attributes[0]) isEqualToString:(__bridge NSString *)kAXWindowRole]) {
            CGRect bounds = AXBounds(attributes[2], attributes[3]);
            if (!CGRectIsEmpty(bounds) && CGRectContainsRect(displayBounds, bounds)) {
                window = UniqueGraphicsWindow(windows, pid, AXString(attributes[1]), bounds);
            }
        }
    }
    __attribute__((objc_precise_lifetime)) id rootObject = AXWindowForGraphicsWindow(app, window, windows, pid, deadline);
    AXUIElementRef root = AXElement(rootObject);
    AXUIElementRef focusedWindow = AXElement(focused);
    if (!root || (displayRead && (!focusedWindow || !CFEqual(focusedWindow, root)))) {
        return Failure(@"capability_unavailable", @"The authorized window does not have an unambiguous visible accessibility root.", NO);
    }
    CGRect bounds = WindowBounds(window);
    NSString *windowId = displayRead ? WindowID([window[(__bridge NSString *)kCGWindowNumber] unsignedIntValue], pid) : target;
    NSMutableArray *nodes = [NSMutableArray array];
    NSMutableDictionary<NSNumber *, VanoraAXElement *> *candidates = interactive && InputAuthorized()
        ? [NSMutableDictionary dictionary] : nil;
    BOOL truncated = NO;
    // Keep time in reserve to confirm the window and its authorization before returning any content.
    CollectAXNodes(rootObject, root, pid, bounds, 0, deadline - (candidates ? 0.65 : 0.35),
        [NSMutableSet set], nodes, &truncated, candidates);

    if (!ScreenAuthorized() || !AXIsProcessTrusted()) {
        return Failure(@"permission_denied", @"Desktop or Accessibility access ended during the read.", NO);
    }
    NSArray<NSDictionary *> *currentWindows = WindowInfo();
    NSDictionary *current = WindowForTarget(currentWindows, windowId);
    __attribute__((objc_precise_lifetime)) id checkObject = AXWindowForGraphicsWindow(app, current, currentWindows, pid, deadline);
    AXUIElementRef check = AXElement(checkObject);
    if (!check || !CFEqual(root, check) || !CGRectEqualToRect(bounds, WindowBounds(current))
        || ![displays isEqualToArray:DisplaySnapshot()]) {
        return Failure(@"target_changed", @"The desktop source changed during the accessibility read.", NO);
    }
    if (displayRead && !AXWindowFocused(app, root, pid, deadline)) {
        return Failure(@"target_changed", @"The focused window changed during the accessibility read.", NO);
    }
    if (!ScreenAuthorized() || !AXIsProcessTrusted()) {
        return Failure(@"permission_denied", @"Desktop or Accessibility access ended during the read.", NO);
    }
    if (!nodes.count) {
        return Failure(@"capability_unavailable", @"No visible accessibility data was available for the authorized window.", NO);
    }
    NSDictionary *tree = @{@"nodes": nodes, @"truncated": @(truncated)};
    if (!interactive) return Result(tree);

    NSMutableDictionary<NSNumber *, VanoraAXElement *> *visible = [NSMutableDictionary dictionary];
    if (candidates.count && InputAuthorized() && AXWindowFocused(app, root, pid, deadline)) {
        for (NSNumber *index in [candidates.allKeys sortedArrayUsingSelector:@selector(compare:)]) {
            VanoraAXElement *candidate = candidates[index];
            if (AXElementOnDisplay(candidate.bounds, displays)
                && AXHitsElement(system, AXElement(candidate.object), candidate.bounds, currentWindows, current, deadline - 0.13)) {
                visible[index] = candidate;
            }
        }
    }
    if (!ScreenAuthorized() || !AXIsProcessTrusted()) {
        return Failure(@"permission_denied", @"Desktop or Accessibility access ended during the read.", NO);
    }
    if (visible.count && InputAuthorized() && AXWindowFocused(app, root, pid, deadline)) {
        accessibilitySnapshot = [VanoraAXSnapshot new];
        accessibilitySnapshot.target = target;
        accessibilitySnapshot.windowId = windowId;
        accessibilitySnapshot.root = rootObject;
        accessibilitySnapshot.displays = displays;
        accessibilitySnapshot.windowBounds = bounds;
        accessibilitySnapshot.observedAt = NSProcessInfo.processInfo.systemUptime;
        accessibilitySnapshot.elements = visible;
    }
    NSArray *invokable = [accessibilitySnapshot.elements.allKeys sortedArrayUsingSelector:@selector(compare:)] ?: @[];
    return Result(@{@"tree": tree, @"invokableNodes": invokable});
}

static NSDictionary *InvokeAccessibility(NSString *target, NSNumber *index) {
    __attribute__((objc_precise_lifetime)) VanoraAXSnapshot *snapshot = accessibilitySnapshot;
    accessibilitySnapshot = nil;
    if (!ScreenAuthorized() || !InputAuthorized()) {
        return Failure(@"permission_denied", @"Desktop or Accessibility input access has ended.", NO);
    }
    VanoraAXElement *candidate = [index isKindOfClass:NSNumber.class] ? snapshot.elements[index] : nil;
    if (!candidate || ![snapshot.target isEqualToString:target]
        || NSProcessInfo.processInfo.systemUptime - snapshot.observedAt >= AXActionLifetime) {
        return Failure(@"snapshot_stale", @"The accessibility element no longer belongs to the current snapshot.", NO);
    }
    NSArray<NSDictionary *> *windows = WindowInfo();
    NSDictionary *window = WindowForTarget(windows, snapshot.windowId);
    if (!window || !CGRectEqualToRect(snapshot.windowBounds, WindowBounds(window))
        || ![snapshot.displays isEqualToArray:DisplaySnapshot()]) {
        return Failure(@"target_changed", @"The authorized window or display layout changed.", NO);
    }
    pid_t pid = [window[(__bridge NSString *)kCGWindowOwnerPID] intValue];
    const NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + 1.5;
    __attribute__((objc_precise_lifetime)) id systemObject = AXSystemWithTimeout();
    AXUIElementRef system = AXElement(systemObject);
    __attribute__((objc_precise_lifetime)) id application = CFBridgingRelease(AXUIElementCreateApplication(pid));
    AXUIElementRef app = AXElement(application);
    __attribute__((objc_precise_lifetime)) id rootObject = AXWindowForGraphicsWindow(app, window, windows, pid, deadline);
    AXUIElementRef root = AXElement(rootObject);
    AXUIElementRef element = AXElement(candidate.object);
    if (!system || !root || !CFEqual(root, AXElement(snapshot.root)) || !AXHasOwner(element, pid)
        || !AXWindowFocused(app, root, pid, deadline)) {
        return Failure(@"target_unsafe", @"The authorized window no longer has a confirmed accessibility focus.", NO);
    }

    NSArray *attributes = AXReadAttributes(element, @[(__bridge NSString *)kAXRoleAttribute,
        (__bridge NSString *)kAXSubroleAttribute, (__bridge NSString *)kAXPositionAttribute,
        (__bridge NSString *)kAXSizeAttribute, (__bridge NSString *)kAXWindowAttribute,
        (__bridge NSString *)kAXEnabledAttribute], deadline);
    NSString *role = AXString(attributes[0]);
    AXUIElementRef ownerWindow = AXElement(attributes[4]);
    CGRect bounds = AXBounds(attributes[2], attributes[3]);
    if (!attributes || !AXSubroleIsReadable(attributes[1]) || !AXPressRole(role, AXString(attributes[1]))
        || ![role isEqualToString:candidate.role] || !ownerWindow || !CFEqual(ownerWindow, root)
        || attributes[5] != (__bridge id)kCFBooleanTrue || !CGRectEqualToRect(bounds, candidate.bounds)
        || !CGRectContainsRect(snapshot.windowBounds, bounds) || !AXElementOnDisplay(bounds, snapshot.displays)) {
        return Failure(@"snapshot_stale", @"The accessibility control changed or is disabled.", NO);
    }
    NSString *label = AXLabel(element, role, deadline);
    if ((label || candidate.label) && ![label isEqualToString:candidate.label]) {
        return Failure(@"snapshot_stale", @"The accessibility control changed.", NO);
    }
    NSArray<NSDictionary *> *currentWindows = WindowInfo();
    NSDictionary *current = WindowForTarget(currentWindows, snapshot.windowId);
    if (!current || !CGRectEqualToRect(snapshot.windowBounds, WindowBounds(current))
        || ![snapshot.displays isEqualToArray:DisplaySnapshot()]
        || !AXSupportsPress(element, deadline)
        || !AXHitsElement(system, element, bounds, currentWindows, current, deadline)
        || !AXWindowFocused(app, root, pid, deadline) || !AXTimeRemaining(deadline)) {
        return Failure(@"target_unsafe", @"The accessibility control is no longer visible and actionable.", NO);
    }
    if (!ScreenAuthorized() || !InputAuthorized()) {
        return Failure(@"permission_denied", @"Desktop or Accessibility input access has ended.", NO);
    }
    AXError error = AXUIElementPerformAction(element, kAXPressAction);
    return error == kAXErrorSuccess ? Result(nil)
        : Failure(@"delivery_unknown", @"macOS did not confirm the accessibility action.", YES);
}

static NSDictionary *CheckKeyboardTarget(NSString *target, NSDictionary *targetWindow,
    NSArray<NSDictionary *> *windows, pid_t pid, NSNumber **pasteWindow) {
    NSString *focusError = @"The target window does not have confirmed keyboard focus.";
    const NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + 1.0;
    if (!AXSystemWithTimeout()) return Failure(@"target_unsafe", focusError, NO);

    __attribute__((objc_precise_lifetime)) id application = CFBridgingRelease(AXUIElementCreateApplication(pid));
    AXUIElementRef app = AXElement(application);
    __attribute__((objc_precise_lifetime)) id focusObject = AXRead(app, kAXFocusedWindowAttribute, deadline);
    AXUIElementRef focus = AXElement(focusObject);
    NSArray *attributes = AXHasOwner(focus, pid) ? AXWindowAttributes(focus, deadline) : nil;
    if (![AXString(attributes[0]) isEqualToString:(__bridge NSString *)kAXWindowRole]) {
        return Failure(@"target_unsafe", focusError, NO);
    }
    NSString *title = AXString(attributes[1]);
    CGRect bounds = AXBounds(attributes[2], attributes[3]);
    NSDictionary *front = UniqueGraphicsWindow(windows, pid, title, bounds);
    NSNumber *windowNumber = front[(__bridge NSString *)kCGWindowNumber];
    if (!windowNumber || (targetWindow && front != targetWindow)) {
        return Failure(@"target_unsafe", focusError, NO);
    }

    // A foreground application can give keyboard focus to a panel in front of its normal window.
    __attribute__((objc_precise_lifetime)) id root = AXWindowForGraphicsWindow(app, front, windows, pid, deadline);
    AXUIElementRef focusedWindow = AXElement(root);
    if (!focusedWindow || !CFEqual(focusedWindow, focus)) {
        return Failure(@"target_unsafe", focusError, NO);
    }

    // AX queries can block while the layout or the visible window set changes.
    NSArray<NSDictionary *> *currentWindows = WindowInfo();
    NSDictionary *currentTarget = nil;
    if (!currentWindows || !MatchesFrame(target, currentWindows, &currentTarget)) {
        return Failure(@"target_changed", @"The selected desktop target moved, closed or changed displays.", NO);
    }
    NSDictionary *currentFocus = UniqueGraphicsWindow(currentWindows, pid, title, bounds);
    if (![windowNumber isEqual:currentFocus[(__bridge NSString *)kCGWindowNumber]]
        || (currentTarget && currentFocus != currentTarget)) {
        return Failure(@"target_unsafe", focusError, NO);
    }
    if (!currentTarget && !CGRectContainsRect(savedRect, bounds)) {
        return Failure(@"target_unsafe", @"The focused window extends beyond the selected display.", NO);
    }
    if (!AXWindowFocused(app, focus, pid, deadline) || !AXTimeRemaining(deadline)) {
        return Failure(@"target_unsafe", focusError, NO);
    }
    if (!ScreenAuthorized() || !InputAuthorized()) {
        return Failure(@"permission_denied", @"Desktop or Accessibility input access has ended.", NO);
    }
    if (pasteWindow) *pasteWindow = windowNumber;
    return nil;
}

static NSDictionary *Paste(NSString *target, NSDictionary *targetWindow,
    NSArray<NSDictionary *> *windows, pid_t pid, NSDictionary *input) {
    if (input[@"clipboardWrite"] != (__bridge id)kCFBooleanTrue) {
        return Failure(@"permission_denied", @"This desktop grant does not permit clipboard writes.", NO);
    }
    NSString *text = [input[@"text"] isKindOfClass:NSString.class] ? input[@"text"] : nil;
    const NSUInteger byteLength = [text lengthOfBytesUsingEncoding:NSUTF8StringEncoding];
    if (byteLength == 0 || byteLength > 4096) {
        return Failure(@"invalid_request", @"Clipboard paste requires bounded Unicode text.", NO);
    }
    for (NSUInteger index = 0; index < text.length; index++) {
        const unichar character = [text characterAtIndex:index];
        if (character < 32 || (character >= 0x7f && character <= 0x9f)) {
            return Failure(@"invalid_request", @"Clipboard paste text contains a control character.", NO);
        }
    }

    NSNumber *windowNumber = nil;
    NSDictionary *focusFailure = CheckKeyboardTarget(target, targetWindow, windows, pid, &windowNumber);
    if (focusFailure) return focusFailure;
    CGKeyCode code = 0;
    CGEventFlags modifiers = kCGEventFlagMaskCommand;
    if (!KeyCode(@"v", &code, &modifiers, YES)) {
        return Failure(@"capability_unavailable", @"Command-V is unavailable on the current macOS keyboard layout.", NO);
    }
    __attribute__((objc_precise_lifetime)) id downObject = CFBridgingRelease(CGEventCreateKeyboardEvent(NULL, code, true));
    __attribute__((objc_precise_lifetime)) id upObject = CFBridgingRelease(CGEventCreateKeyboardEvent(NULL, code, false));
    CGEventRef down = (__bridge CGEventRef)downObject;
    CGEventRef up = (__bridge CGEventRef)upObject;
    if (!down || !up) {
        return Failure(@"backend_unavailable", @"Could not create clipboard paste key events.", NO);
    }
    CGEventSetFlags(down, modifiers);
    CGEventSetFlags(up, modifiers);

    NSPasteboard *pasteboard = NSPasteboard.generalPasteboard;
    if (!pasteboard) {
        return Failure(@"backend_unavailable", @"The macOS pasteboard is unavailable.", NO);
    }
    @try {
        // Ownership protects the write from racing a subsequent clipboard owner.
        NSInteger change = [pasteboard declareTypes:@[NSPasteboardTypeString] owner:nil];
        if (pasteboard.changeCount != change || ![pasteboard setString:text forType:NSPasteboardTypeString]) {
            return Failure(@"clipboard_changed", @"The clipboard changed before the paste shortcut could be sent.", NO);
        }
        NSArray<NSDictionary *> *currentWindows = WindowInfo();
        NSDictionary *currentTarget = nil;
        if (!currentWindows || !MatchesFrame(target, currentWindows, &currentTarget)) {
            return Failure(@"clipboard_changed", @"The clipboard was written, but the desktop target changed before pasting.", NO);
        }
        NSNumber *currentWindow = nil;
        if (CheckKeyboardTarget(target, currentTarget, currentWindows, pid, &currentWindow)
            || ![windowNumber isEqual:currentWindow] || pasteboard.changeCount != change) {
            return Failure(@"clipboard_changed", @"The paste shortcut was withheld after a clipboard or focus change.", NO);
        }
        // Limit delivery to the process whose focused window was just verified.
        CGEventPostToPid(pid, down);
        CGEventPostToPid(pid, up);
        return Result(nil);
    } @catch (NSException *exception) {
        (void)exception;
        return Failure(@"clipboard_changed", @"The clipboard may have changed. macOS did not confirm the paste operation.", YES);
    }
}

static NSDictionary *Input(NSDictionary *request) {
    accessibilitySnapshot = nil;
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
        pid_t pid = frontmost.processIdentifier;
        if ([kind isEqualToString:@"paste"]) {
            return Paste(target, targetWindow, windows, pid, input);
        }
        BOOL typing = [kind isEqualToString:@"type"];
        BOOL hold = [kind isEqualToString:@"key_down"];
        if (!typing && !hold && ![kind isEqualToString:@"key_press"]) {
            return Failure(@"invalid_request", @"Unknown macOS input operation.", NO);
        }
        NSString *text = typing ? input[@"text"] : nil;
        CGKeyCode code = 0;
        CGEventFlags mods = 0;
        if (!typing) {
            for (NSString *modifier in input[@"modifiers"]) {
                if ([modifier isEqualToString:@"Ctrl"]) mods |= kCGEventFlagMaskControl;
                if ([modifier isEqualToString:@"Shift"]) mods |= kCGEventFlagMaskShift;
                if ([modifier isEqualToString:@"Alt"]) mods |= kCGEventFlagMaskAlternate;
                if ([modifier isEqualToString:@"Meta"]) mods |= kCGEventFlagMaskCommand;
            }
            if (!KeyCode(input[@"key"], &code, &mods, NO)) {
                return Failure(@"capability_unavailable", @"The key is unavailable on the current macOS keyboard layout.", NO);
            }
        }
        NSDictionary *targetFailure = CheckKeyboardTarget(target, targetWindow, windows, pid, NULL);
        if (targetFailure) return targetFailure;
        if (pid <= 0 || frontmost.terminated || ![frontmost isEqual:NSWorkspace.sharedWorkspace.frontmostApplication]) {
            return Failure(@"target_unsafe", @"The foreground application changed before keyboard input.", NO);
        }
        // Route to the application verified by Accessibility even if focus changes again.
        if (!PostKey(pid, code, mods, YES, text)) {
            return Failure(@"backend_unavailable", @"Could not create a keyboard event.", NO);
        }
        heldKeyApplication = frontmost;
        heldKeyCode = code;
        heldFlags = mods;
        heldKeyText = text;
        if (!hold && !ReleaseInput()) {
            return Failure(@"delivery_unknown", @"Could not confirm release of the key.", YES);
        }
        return Result(nil);
    }
    return Failure(@"invalid_request", @"Unknown macOS input operation.", NO);
}

static NSDictionary *HandleRequest(NSDictionary *request) {
    NSString *op = request[@"op"];
    if ([op isEqualToString:@"probe"]) {
        BOOL screen = ScreenAuthorized();
        BOOL input = screen && InputAuthorized();
        BOOL sessionActive = !desktopSessionEnded;
        NSMutableDictionary *permissions = [@{@"screen": @(screen), @"input": @(input),
            @"sessionActive": @(sessionActive), @"accessibilityActions": @YES, @"clipboardPaste": @YES,
            @"nativePicker": @(NativePickerAvailable()), @"nativeActive": @([nativeSelection validateSource])} mutableCopy];
        NSString *window = request[@"windowTarget"];
        if (screen && [window isKindOfClass:NSString.class]) {
            NSNumber *present = WindowPresent(window);
            if (present) permissions[@"windowPresent"] = present;
        }
        NSString *display = request[@"displayTarget"];
        if (screen && [display isKindOfClass:NSString.class]) {
            NSNumber *present = DisplayPresent(display);
            if (present) permissions[@"displayPresent"] = present;
        }
        return Result(permissions);
    }
    if ([op isEqualToString:@"selectNative"]) return SelectNative();
    if ([op isEqualToString:@"captureNative"]) return CaptureNative();
    if ([op isEqualToString:@"closeNative"]) {
        CloseNative();
        return Result(nil);
    }
    if ([op isEqualToString:@"discard_accessibility"]) {
        accessibilitySnapshot = nil;
        return Result(nil);
    }
    if ([op isEqualToString:@"release"]) {
        return ReleaseInput() ? Result(nil) : Failure(@"delivery_unknown", @"Could not release desktop input.", YES);
    }
    if (nativeSelectionAttempted) {
        return Failure(@"capability_unavailable", @"The macOS sharing-picker grant only allows native screenshot observation.", NO);
    }
    if ([op isEqualToString:@"targets"]) return Targets();
    if ([op isEqualToString:@"capture"]) return Capture(request[@"target"]);
    if ([op isEqualToString:@"accessibility"]) return ReadAccessibility(request[@"target"], NO);
    if ([op isEqualToString:@"accessibility_snapshot"]) return ReadAccessibility(request[@"target"], YES);
    if ([op isEqualToString:@"invoke_accessibility"]) return InvokeAccessibility(request[@"target"], request[@"nodeIndex"]);
    if ([op isEqualToString:@"input"]) return Input(request);
    return Failure(@"invalid_request", @"Unknown macOS desktop operation.", NO);
}

static BOOL ReplyToRecord(const char *line, size_t length) {
    @autoreleasepool {
        NSData *record = [NSData dataWithBytes:line length:length];
        id request = [NSJSONSerialization JSONObjectWithData:record options:0 error:NULL];
        NSDictionary *reply;
        @try {
            reply = [request isKindOfClass:NSDictionary.class] ? HandleRequest(request)
                : Failure(@"invalid_request", @"Invalid macOS desktop record.", NO);
        } @catch (NSException *exception) {
            (void)exception;
            reply = Failure(@"delivery_unknown", @"The macOS desktop helper could not complete the request.", YES);
        }
        NSData *bytes = [NSJSONSerialization dataWithJSONObject:reply options:0 error:NULL];
        if (reply[@"result"] && [request isKindOfClass:NSDictionary.class]
            && [request[@"op"] isEqualToString:@"captureNative"]
            && (!DesktopActive() || DesktopClientClosed() || ![nativeSelection validateSource])) {
            CloseNative();
            reply = Failure(@"session_closed", @"The macOS sharing session ended.", NO);
            bytes = [NSJSONSerialization dataWithJSONObject:reply options:0 error:NULL];
        }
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
    CloseNative();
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
