// The picker grants one fixed filter. Only an explicit desktop session may
// enumerate sources, and its filter is built afresh for each image.
#if __has_include(<AppKit/AppKit.h>)
#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <ImageIO/ImageIO.h>
#import <QuartzCore/QuartzCore.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#define GA_WINDOW_API API_AVAILABLE(macos(15.2))
#define GA_CAN_SHARE @available(macOS 15.2, *)
#else
#import "mac_window.h"
#endif
#include <stdatomic.h>

static NSString *const stopped = @"Window sharing stopped.";
static NSString *const changed = @"The window changed. View it again before acting.";
static NSString *const uncertain = @"Input may already have reached the app. Check the window before trying again.";
static NSString *const focus = @"Select the shared window and close any sheets or dialogs first.";
static NSString *const secure = @"Can't send input to a secure or unverified field.";
static NSString *const interrupted = @"You took over. View the window again before continuing.";
static NSString *const desktopChanged = @"The desktop changed. View the display again before acting.";
static NSString *const displayLost = @"The displays changed. Share the desktop again.";
static NSString *const recording = @"To share the desktop, allow gratefulagents in System Settings → Privacy & Security → Screen & System Audio Recording, then reopen the app.";

// Preflights only. The picker works without blanket screen-recording access.
bool ga_window_recording(void) { return CGPreflightScreenCaptureAccess(); }
bool ga_window_accessibility(void) { return AXIsProcessTrusted() && CGPreflightPostEventAccess(); }
bool ga_window_listening(void) { return CGPreflightListenEventAccess(); }

static void mainThread(dispatch_block_t block) {
    if (NSThread.isMainThread) block();
    else dispatch_sync(dispatch_get_main_queue(), block);
}

// Called only from the permission button in Settings.
bool ga_desktop_request(void) {
    if (GA_CAN_SHARE) {
        __block bool granted;
        mainThread(^{ granted = CGRequestScreenCaptureAccess(); });
        return granted;
    }
    return false;
}

static BOOL sensitive(NSString *bundle, NSString *name) {
    if (!bundle.length || [bundle isEqual:NSBundle.mainBundle.bundleIdentifier]) return YES;
    NSString *identity = [NSString stringWithFormat:@"%@ %@", bundle, name];
    for (NSString *part in @[@"gratefulagents", @"password", @"agilebits", @"1passwd", @"bitwarden",
                             @"dashlane", @"keepass", @"lastpass", @"protonpass", @"proton.pass",
                             @"proton pass", @"macpass", @"enpass", @"nordpass", @"keepersecurity",
                             @"roboform", @"strongbox", @"authenticator", @"system settings", @"securityagent",
                             @"keychain", @"com.apple.systempreferences", @"com.apple.systemsettings",
                             @"com.apple.security", @"com.apple.loginwindow", @"com.apple.auth",
                             @"com.apple.localauthentication", @"com.apple.tcc", @"com.apple.usernotification",
                             @"com.apple.coreauth", @"com.apple.accessibilityuiserver", @"com.apple.coreservicesuiagent",
                             @"com.apple.controlcenter", @"com.apple.notificationcenter"]) {
        if ([identity rangeOfString:part options:NSCaseInsensitiveSearch].location != NSNotFound) return YES;
    }
    return NO;
}

static BOOL excluded(NSRunningApplication *app) {
    return app.processIdentifier == getpid() || app.activationPolicy != NSApplicationActivationPolicyRegular ||
           sensitive(app.bundleIdentifier, app.localizedName);
}

static BOOL protectedTitle(NSString *title) {
    if (!title.length) return NO;
    for (NSString *part in @[@"password", @"bitwarden", @"proton pass", @"dashlane", @"lastpass", @"keepass",
                             @"keychain", @"authentication", @"privacy & security", @"permission",
                             @"verification code", @"sign in", @"passkey", @"unlock", @"security agent"]) {
        if ([title rangeOfString:part options:NSCaseInsensitiveSearch].location != NSNotFound) return YES;
    }
    return NO;
}

typedef enum {
    GAView, GAClear, GAPoint, GACircle, GAHighlight, GAArrow,
    GAMove, GAClick, GADrag, GAScroll, GAType, GAPress, GAOpen
} Action;

typedef struct {
    Action action;
    BOOL foreground, reviewed;
    CGPoint start, end; // In points from the image's top left.
    CGMouseButton button;
    int count, dx, dy;
    CGKeyCode key;
    CGEventFlags flags;
} Step;

static BOOL keyChord(NSString *key, Step *step) {
    if (![key isKindOfClass:NSString.class] || !key.length || key.length > 48) return NO;
    if ([key hasSuffix:@"+"]) key = [[key substringToIndex:key.length - 1] stringByAppendingString:@"plus"];
    NSArray *parts = [key componentsSeparatedByString:@"+"];
    CGEventFlags flags = 0;
    for (NSUInteger i = 0; i + 1 < parts.count; i++) {
        NSString *mod = parts[i];
        CGEventFlags flag;
        if ([mod isEqual:@"cmd"] || [mod isEqual:@"command"]) flag = kCGEventFlagMaskCommand;
        else if ([mod isEqual:@"ctrl"] || [mod isEqual:@"control"]) flag = kCGEventFlagMaskControl;
        else if ([mod isEqual:@"alt"] || [mod isEqual:@"option"]) flag = kCGEventFlagMaskAlternate;
        else if ([mod isEqual:@"shift"]) flag = kCGEventFlagMaskShift;
        else return NO;
        if (flags & flag) return NO;
        flags |= flag;
    }
    NSString *base = parts.lastObject;
    if ([base isEqual:@"plus"]) base = @"+";
    if (base.length == 1) {
        NSRange shifted = [@"~!@#$%^&*()_+{}|:\"<>?" rangeOfString:base];
        if (shifted.location != NSNotFound) {
            base = [@"`1234567890-=[]\\;',./" substringWithRange:shifted];
            flags |= kCGEventFlagMaskShift;
        }
    }
    NSDictionary *codes = @{
        @"a": @(kVK_ANSI_A), @"b": @(kVK_ANSI_B), @"c": @(kVK_ANSI_C), @"d": @(kVK_ANSI_D),
        @"e": @(kVK_ANSI_E), @"f": @(kVK_ANSI_F), @"g": @(kVK_ANSI_G), @"h": @(kVK_ANSI_H),
        @"i": @(kVK_ANSI_I), @"j": @(kVK_ANSI_J), @"k": @(kVK_ANSI_K), @"l": @(kVK_ANSI_L),
        @"m": @(kVK_ANSI_M), @"n": @(kVK_ANSI_N), @"o": @(kVK_ANSI_O), @"p": @(kVK_ANSI_P),
        @"q": @(kVK_ANSI_Q), @"r": @(kVK_ANSI_R), @"s": @(kVK_ANSI_S), @"t": @(kVK_ANSI_T),
        @"u": @(kVK_ANSI_U), @"v": @(kVK_ANSI_V), @"w": @(kVK_ANSI_W), @"x": @(kVK_ANSI_X),
        @"y": @(kVK_ANSI_Y), @"z": @(kVK_ANSI_Z), @"0": @(kVK_ANSI_0), @"1": @(kVK_ANSI_1),
        @"2": @(kVK_ANSI_2), @"3": @(kVK_ANSI_3), @"4": @(kVK_ANSI_4), @"5": @(kVK_ANSI_5),
        @"6": @(kVK_ANSI_6), @"7": @(kVK_ANSI_7), @"8": @(kVK_ANSI_8), @"9": @(kVK_ANSI_9),
        @"-": @(kVK_ANSI_Minus), @"=": @(kVK_ANSI_Equal), @"[": @(kVK_ANSI_LeftBracket),
        @"]": @(kVK_ANSI_RightBracket), @"\\": @(kVK_ANSI_Backslash), @";": @(kVK_ANSI_Semicolon),
        @"'": @(kVK_ANSI_Quote), @",": @(kVK_ANSI_Comma), @".": @(kVK_ANSI_Period),
        @"/": @(kVK_ANSI_Slash), @"`": @(kVK_ANSI_Grave), @"space": @(kVK_Space),
        @"return": @(kVK_Return), @"enter": @(kVK_Return), @"tab": @(kVK_Tab),
        @"escape": @(kVK_Escape), @"esc": @(kVK_Escape), @"backspace": @(kVK_Delete),
        @"delete": @(kVK_ForwardDelete), @"left": @(kVK_LeftArrow), @"right": @(kVK_RightArrow),
        @"up": @(kVK_UpArrow), @"down": @(kVK_DownArrow), @"home": @(kVK_Home),
        @"end": @(kVK_End), @"pageup": @(kVK_PageUp), @"pagedown": @(kVK_PageDown)
    };
    NSNumber *code = codes[base];
    if (!code) return NO;
    if (flags & kCGEventFlagMaskCommand) {
        if ([@[@"tab", @"space", @"`", @"esc", @"escape"] containsObject:base]) return NO;
        if ((flags & kCGEventFlagMaskShift) && [@[@"3", @"4", @"5", @"6", @"q"] containsObject:base]) return NO;
        if ((flags & kCGEventFlagMaskControl) && [base isEqual:@"q"]) return NO;
    }
    step->key = code.unsignedShortValue;
    step->flags = flags;
    return YES;
}

static double number(id value) {
    if (![value isKindOfClass:NSNumber.class] || CFGetTypeID((__bridge CFTypeRef)value) == CFBooleanGetTypeID())
        return NAN;
    return [value doubleValue];
}

static BOOL point(id x, id y, CGSize pixels, CGSize points, CGPoint *out) {
    double a = number(x), b = number(y);
    if (!(a >= 0 && a < pixels.width && b >= 0 && b < pixels.height && trunc(a) == a && trunc(b) == b)) return NO;
    *out = CGPointMake(a * points.width / pixels.width, b * points.height / pixels.height);
    return YES;
}

static BOOL line(NSString *text, NSUInteger limit) {
    if (![text isKindOfClass:NSString.class] || !text.length || text.length > limit) return NO;
    for (NSUInteger i = 0; i < text.length; i++) {
        unichar c = [text characterAtIndex:i];
        if (c < 32 || (c >= 127 && c <= 159) || (c >= 0x2028 && c <= 0x202e) || (c >= 0x2066 && c <= 0x2069))
            return NO;
    }
    return YES;
}

static NSString *parse(NSDictionary *args, BOOL control, BOOL desktop, CGSize pixels, CGSize points, Step *s) {
    if (![args isKindOfClass:NSDictionary.class]) return @"Expected a window action.";
    NSArray *actions = @[@"view", @"clear", @"point", @"circle", @"highlight", @"arrow",
                         @"move", @"click", @"drag", @"scroll", @"type", @"press", @"open"];
    NSUInteger index = [actions indexOfObject:args[@"action"] ?: @""];
    if (index == NSNotFound) return @"Unknown window action.";
    s->action = (Action)index;
    if (args[@"display"] && (!desktop || s->action != GAView)) return @"Switch displays with a desktop view first.";
    if (s->action == GAOpen && (!desktop || !control)) return @"Opening apps requires desktop control.";
    if (s->action >= GAMove && !control) return @"You chose guidance only.";
    if (args[@"preview"] && ![args[@"preview"] isEqual:@NO]) return @"A preview can't send input.";
    id front = args[@"foreground"];
    if (front && CFGetTypeID((__bridge CFTypeRef)front) != CFBooleanGetTypeID())
        return @"Foreground must be true or false.";
    s->foreground = [front boolValue];
    if (s->foreground && s->action < GAMove) return @"Only input can bring a window forward.";
    if (s->action == GAView || s->action == GAClear) return nil;
    if (pixels.width == 0 || number(args[@"width"]) != pixels.width || number(args[@"height"]) != pixels.height)
        return @"Use the width and height of the last window image.";

    if (s->action == GAOpen) return line(args[@"app"], 80) ? nil : @"Give the exact name of an installed app.";
    if (s->action == GAPress) return keyChord(args[@"key"], s) ? nil : @"Unsupported key or shortcut.";
    if (s->action == GAType) {
        id reviewed = args[@"reviewed"];
        s->reviewed = desktop && reviewed && CFGetTypeID((__bridge CFTypeRef)reviewed) == CFBooleanGetTypeID()
            && [reviewed boolValue];
        return line(args[@"text"], 2000) ? nil : @"Type one line of at most 2000 characters.";
    }
    BOOL pair = s->action == GADrag || s->action == GAHighlight || s->action == GAArrow;
    if (!point(args[@"x"], args[@"y"], pixels, points, &s->start) ||
        (pair && !point(args[@"x2"], args[@"y2"], pixels, points, &s->end)))
        return @"Use coordinates inside the last window image.";
    if (pair && CGPointEqualToPoint(s->start, s->end)) return @"Choose two different points.";
    if (s->action == GAPoint && args[@"label"] && !line(args[@"label"], 60))
        return @"Use a short label of at most 60 characters.";
    if (s->action == GAClick) {
        NSUInteger button = [@[@"left", @"right", @"middle"] indexOfObject:args[@"button"] ?: @"left"];
        double count = number(args[@"count"] ?: @1);
        if (button == NSNotFound || !(count >= 1 && count <= 3 && trunc(count) == count))
            return @"Use left, middle or right and a click count from 1 to 3.";
        s->button = (CGMouseButton)button;
        s->count = (int)count;
    }
    if (s->action == GAScroll) {
        double dx = number(args[@"dx"] ?: @0), dy = number(args[@"dy"] ?: @0);
        if (!(fabs(dx) <= 100 && fabs(dy) <= 100 && trunc(dx) == dx && trunc(dy) == dy && (dx != 0 || dy != 0)))
            return @"Scroll by 1 to 100 whole lines on either axis.";
        s->dx = (int)dx;
        s->dy = (int)dy;
    }
    return nil;
}

// AppKit uses the bottom of the primary screen. Quartz and AX use its top.
static CGFloat flip(CGFloat y) {
    return NSMaxY(NSScreen.screens.firstObject.frame) - y;
}

static NSPanel *panel(NSRect frame) {
    NSPanel *p = [[NSPanel alloc] initWithContentRect:frame styleMask:NSWindowStyleMaskNonactivatingPanel
                                             backing:NSBackingStoreBuffered defer:NO];
    p.releasedWhenClosed = NO;
    p.canHide = NO;
    p.hidesOnDeactivate = NO;
    p.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                           NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorIgnoresCycle;
    p.opaque = NO;
    p.backgroundColor = NSColor.clearColor;
    return p;
}

@interface GAGuide : NSView
@property Step step;
@property (copy) NSString *label;
@end

@implementation GAGuide
- (BOOL)isFlipped { return YES; }

- (void)drawRect:(NSRect)dirty {
    CGPoint a = _step.start, b = _step.end;
    NSColor *ink = [NSColor colorWithSRGBRed:0.53 green:0.79 blue:1 alpha:1];
    NSBezierPath *path;
    if (_step.action == GAArrow) {
        path = [NSBezierPath bezierPath];
        [path moveToPoint:a];
        [path lineToPoint:b];
        CGFloat angle = atan2(b.y - a.y, b.x - a.x);
        for (int i = -1; i <= 1; i += 2) {
            [path moveToPoint:b];
            [path lineToPoint:NSMakePoint(b.x - 16*cos(angle + i*0.5), b.y - 16*sin(angle + i*0.5))];
        }
    } else if (_step.action == GAHighlight) {
        NSRect box = NSMakeRect(MIN(a.x,b.x), MIN(a.y,b.y), fabs(b.x-a.x), fabs(b.y-a.y));
        path = [NSBezierPath bezierPathWithRoundedRect:box xRadius:5 yRadius:5];
        [[ink colorWithAlphaComponent:0.24] setFill];
        [path fill];
    } else {
        CGFloat r = _step.action == GAPoint ? 6 : 25;
        path = [NSBezierPath bezierPathWithOvalInRect:NSMakeRect(a.x-r, a.y-r, 2*r, 2*r)];
        if (_step.action == GAPoint) {
            [ink setFill];
            [path fill];
        }
    }
    path.lineCapStyle = NSLineCapStyleRound;
    [NSColor.blackColor setStroke];
    path.lineWidth = 6;
    [path stroke];
    [ink setStroke];
    path.lineWidth = 3;
    [path stroke];
    if (_label.length) {
        NSDictionary *style = @{NSForegroundColorAttributeName: NSColor.whiteColor,
                                NSFontAttributeName: [NSFont systemFontOfSize:14 weight:NSFontWeightSemibold]};
        CGFloat w = MIN(360, [_label sizeWithAttributes:style].width + 20);
        w = MIN(w, NSWidth(self.bounds));
        CGFloat x = MIN(a.x - w/2, NSWidth(self.bounds) - w);
        x = MAX(0, x);
        NSRect rect = NSMakeRect(x, a.y < 46 ? a.y + 14 : a.y - 44, w, 30);
        [NSColor.blackColor setFill];
        [[NSBezierPath bezierPathWithRoundedRect:rect xRadius:6 yRadius:6] fill];
        [_label drawInRect:NSInsetRect(rect, 10, 6) withAttributes:style];
    }
}
@end

static NSString *openApp(NSString *name, NSString *(^check)(void));

enum { MaxDisplays = 32 };

GA_WINDOW_API
@interface GAWindow : NSObject <SCContentSharingPickerObserver>
@property (atomic) BOOL stopped;
@property (readonly) NSString *name;
@property (readonly) BOOL sent;
@property (readonly) unsigned int displayCount;
@end

@implementation GAWindow {
    BOOL _control;
    dispatch_semaphore_t _picked;
    NSString *_pickError;
    SCContentFilter *_filter;
    NSRunningApplication *_app;
    CGWindowID _wid;
    pid_t _pid;

    // Immutable from start. The main display comes first in Quartz order.
    CGDirectDisplayID _displays[MaxDisplays];
    CGRect _screens[MaxDisplays];
    double _rotation[MaxDisplays];

    // Main thread only.
    NSPanel *_bar, *_guide, *_confirm;
    dispatch_semaphore_t _answer;
    BOOL _approved;
    id _localKeys, _globalKeys;
    NSTimeInterval _escape;
    NSTimer *_timer;

    // One blocking step at a time.
    unsigned int _display;
    NSArray *_stack;
    CGSize _pixels, _points;
    NSData *_previous;
    CGRect _frame;
    id _axApp, _axWindow, _field;
    NSTimeInterval _started;
}

- (NSDictionary *)info {
    if (_app.terminated || ![_app isEqual:[NSRunningApplication runningApplicationWithProcessIdentifier:_pid]])
        return nil;
    NSArray *list = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, _wid));
    NSDictionary *info = list.firstObject;
    if ([info[(__bridge id)kCGWindowNumber] unsignedIntValue] != _wid ||
        [info[(__bridge id)kCGWindowOwnerPID] intValue] != _pid || [info[(__bridge id)kCGWindowLayer] intValue])
        return nil;
    return info;
}

static CGRect bounds(NSDictionary *info) {
    CGRect rect;
    id frame = info[(__bridge id)kCGWindowBounds];
    if (!frame || ![info[(__bridge id)kCGWindowIsOnscreen] boolValue] ||
        !CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)frame, &rect) ||
        CGRectIsEmpty(rect) || CGRectIsInfinite(rect)) return CGRectNull;
    return rect;
}

- (void)clear {
    [_guide orderOut:nil];
    _guide = nil;
}

- (void)answer:(NSButton *)sender {
    if (!_answer) return;
    _approved = sender.tag == 1 && !self.stopped;
    [_confirm orderOut:nil];
    _confirm = nil;
    dispatch_semaphore_signal(_answer);
    _answer = nil;
}

- (void)stop {
    self.stopped = YES;
    [self answer:nil];
    [_timer invalidate];
    _timer = nil;
    if (_localKeys) [NSEvent removeMonitor:_localKeys];
    if (_globalKeys) [NSEvent removeMonitor:_globalKeys];
    _localKeys = _globalKeys = nil;
    [self clear];
    [_bar orderOut:nil];
    _bar = nil;
}

- (CGRect)area {
    return _displayCount ? _screens[_display] : bounds(self.info);
}

- (NSString *)desktopAccess {
    if (self.stopped) return stopped;
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    if (![session[(__bridge id)kCGSessionOnConsoleKey] boolValue] ||
        ![session[(__bridge id)kCGSessionLoginDoneKey] boolValue] ||
        [session[(__bridge id)kCGSessionUserIDKey] unsignedIntValue] != getuid() ||
        [session[@"CGSSessionScreenIsLocked"] boolValue]) return @"The desktop is locked or no longer active.";
    if (!ga_window_recording()) return recording;
    if (_control && !ga_window_accessibility())
        return @"To control the desktop, allow gratefulagents in System Settings → Privacy & Security → Accessibility.";
    CGDirectDisplayID ids[MaxDisplays + 1];
    unsigned int count = 0;
    if (CGGetActiveDisplayList(MaxDisplays + 1, ids, &count) || count != _displayCount) return displayLost;
    for (unsigned int i = 0; i < count; i++) {
        if (ids[i] != _displays[i] || !CGRectEqualToRect(CGDisplayBounds(ids[i]), _screens[i]) ||
            CGDisplayRotation(ids[i]) != _rotation[i]) return displayLost;
    }
    return nil;
}

- (NSString *)checkDesktop {
    NSString *error = [self desktopAccess];
    if (error) {
        self.stopped = YES;
        dispatch_async(dispatch_get_main_queue(), ^{ [self stop]; });
        return error;
    }
    return IsSecureEventInputEnabled() ? @"Finish secure input before sharing the desktop." : nil;
}

- (void)keyDown:(NSEvent *)event {
    if (event.isARepeat || CGEventGetIntegerValueField(event.CGEvent, kCGEventSourceUnixProcessID) == getpid())
        return;
    if (event.keyCode != kVK_Escape) _escape = 0;
    else if (_escape > 0 && event.timestamp - _escape < 1.0) [self stop];
    else _escape = event.timestamp;
}

- (void)placeGuide:(CGRect)frame {
    if (!_guide) return;
    if (CGRectIsNull(frame) || !CGSizeEqualToSize(frame.size, _guide.frame.size)) {
        [self clear];
        return;
    }
    [_guide setFrameOrigin:NSMakePoint(frame.origin.x, flip(CGRectGetMaxY(frame)))];
    if (_displayCount) {
        _guide.level = NSFloatingWindowLevel;
        [_guide orderFrontRegardless];
        return;
    }
    // Keep marks directly above this window, not on top of other apps.
    [_guide orderWindow:NSWindowAbove relativeTo:_wid];
}

- (void)showBar {
    NSString *title = [(_control ? @"Controlling " : @"Guiding ") stringByAppendingString:_name];
    NSTextField *label = [NSTextField labelWithString:title];
    label.font = [NSFont systemFontOfSize:13 weight:NSFontWeightMedium];
    label.lineBreakMode = NSLineBreakByTruncatingTail;
    [label sizeToFit];
    CGFloat w = MIN(255, ceil(NSWidth(label.frame)));
    NSRect screen = NSScreen.mainScreen.visibleFrame;
    _bar = panel(NSMakeRect(NSMaxX(screen) - w - 118, NSMaxY(screen) - 56, w + 100, 40));
    _bar.level = NSStatusWindowLevel;
    _bar.hasShadow = YES;
    _bar.movableByWindowBackground = YES;
    _bar.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    _bar.contentView.wantsLayer = YES;
    _bar.contentView.layer.cornerRadius = 10;
    _bar.contentView.layer.backgroundColor = [NSColor colorWithWhite:0.1 alpha:0.98].CGColor;
    label.frame = NSMakeRect(14, 11, w, 18);
    [_bar.contentView addSubview:label];
    NSButton *button = [NSButton buttonWithTitle:@"Stop" target:self action:@selector(stop)];
    button.frame = NSMakeRect(w + 21, 4, 75, 30);
    button.toolTip = _displayCount ? @"Stop sharing the desktop" : @"Stop sharing this window";
    [_bar.contentView addSubview:button];
    [_bar orderFrontRegardless];

    __weak GAWindow *weak = self;
    _localKeys = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown handler:^NSEvent *(NSEvent *e) {
        [weak keyDown:e];
        return e;
    }];
    // Don't ask for Input Monitoring just to offer a second way to stop.
    if (ga_window_listening() || (_control && AXIsProcessTrusted())) {
        _globalKeys = [NSEvent addGlobalMonitorForEventsMatchingMask:NSEventMaskKeyDown handler:^(NSEvent *e) {
            [weak keyDown:e];
        }];
    }
    _timer = [NSTimer scheduledTimerWithTimeInterval:0.35 repeats:YES block:^(NSTimer *unused) {
        (void)unused;
        if (weak.displayCount) {
            if ([weak desktopAccess]) [weak stop];
            else if (IsSecureEventInputEnabled()) [weak clear];
            return;
        }
        NSDictionary *info = [weak info];
        if (!info) [weak stop];
        else [weak placeGuide:bounds(info)];
    }];
}

- (NSString *)desktop:(BOOL)control {
    _control = control;
    _name = @"Desktop";
    if (CGGetActiveDisplayList(0, NULL, &_displayCount) || !_displayCount || _displayCount > MaxDisplays)
        return @"Couldn't identify the displays on this Mac.";
    unsigned int count = 0;
    if (CGGetActiveDisplayList(MaxDisplays, _displays, &count) || count != _displayCount) return displayLost;
    for (unsigned int i = 0; i < count; i++) {
        _screens[i] = CGDisplayBounds(_displays[i]);
        _rotation[i] = CGDisplayRotation(_displays[i]);
        if (CGRectIsEmpty(_screens[i])) return displayLost;
    }
    NSString *error = [self desktopAccess];
    if (error) return error;
    if (IsSecureEventInputEnabled()) return @"Finish secure input before sharing the desktop.";
    mainThread(^{ [self showBar]; });
    return nil;
}

- (void)finish:(SCContentFilter *)filter error:(NSString *)error {
    if (!_picked) return;
    SCContentSharingPicker *picker = SCContentSharingPicker.sharedPicker;
    [picker removeObserver:self];
    picker.active = NO;
    _pickError = error;
    if (filter) {
        SCWindow *window = filter.includedWindows.firstObject;
        SCRunningApplication *owner = window.owningApplication;
        _wid = window.windowID;
        _pid = owner.processID;
        _app = [NSRunningApplication runningApplicationWithProcessIdentifier:_pid];
        NSString *name = _app.localizedName ?: owner.applicationName;
        if (filter.style != SCShareableContentStyleWindow || filter.includedWindows.count != 1 || !name.length ||
            !_wid || _pid <= 0 || excluded(_app) || ![_app.bundleIdentifier isEqual:owner.bundleIdentifier] ||
            ![self info]) {
            _pickError = @"Choose a single, regular app window, not a password or security window.";
        } else {
            _filter = filter;
            _name = name;
            [self showBar];
        }
    }
    dispatch_semaphore_signal(_picked);
    _picked = nil;
}

- (void)contentSharingPicker:(SCContentSharingPicker *)picker didCancelForStream:(SCStream *)stream {
    dispatch_async(dispatch_get_main_queue(), ^{ [self finish:nil error:nil]; });
}

- (void)contentSharingPicker:(SCContentSharingPicker *)picker didUpdateWithFilter:(SCContentFilter *)filter
                  forStream:(SCStream *)stream {
    dispatch_async(dispatch_get_main_queue(), ^{ [self finish:filter error:nil]; });
}

- (void)contentSharingPickerStartDidFailWithError:(NSError *)error {
    dispatch_async(dispatch_get_main_queue(), ^{ [self finish:nil error:@"macOS couldn't open the window picker."]; });
}

- (NSString *)pick:(BOOL)control {
    _control = control;
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    mainThread(^{
        self->_picked = ready;
        SCContentSharingPickerConfiguration *config = [SCContentSharingPickerConfiguration new];
        config.allowedPickerModes = SCContentSharingPickerModeSingleWindow;
        config.allowsChangingSelectedContent = NO;
        NSMutableSet *bundles = [NSMutableSet setWithObject:@"com.gratefulagents.gratefulagents"];
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            NSString *bundle = app.bundleIdentifier;
            if (bundle && excluded(app)) [bundles addObject:bundle];
        }
        config.excludedBundleIDs = bundles.allObjects;
        config.excludedWindowIDs = [NSApp.windows valueForKey:@"windowNumber"];
        SCContentSharingPicker *picker = SCContentSharingPicker.sharedPicker;
        picker.defaultConfiguration = config;
        picker.maximumStreamCount = @1;
        [picker addObserver:self];
        picker.active = YES;
        [picker presentPickerUsingContentStyle:SCShareableContentStyleWindow];
    });
    if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 180 * NSEC_PER_SEC))) {
        mainThread(^{ [self finish:nil error:@"The window picker timed out."]; });
    }
    return _pickError;
}

// Compare small color samples rather than PNG bytes. Allow a blinking caret,
// but require a new view if an appreciable part of the window changed.
static NSData *sample(CGImageRef image) {
    size_t width = 256, height = 192;
    NSMutableData *data = [NSMutableData dataWithLength:width * height * 4];
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef context = CGBitmapContextCreate(data.mutableBytes, width, height, 8, width * 4,
                                                space, kCGImageAlphaPremultipliedLast);
    CGColorSpaceRelease(space);
    if (!context) return nil;
    CGContextDrawImage(context, CGRectMake(0, 0, width, height), image);
    CGContextRelease(context);
    return data;
}

static BOOL similar(NSData *before, NSData *now) {
    if (!before || !now || before.length != now.length) return NO;
    const uint8_t *a = before.bytes, *b = now.bytes;
    size_t differences = 0;
    for (size_t i = 0; i < now.length; i += 4) {
        if (abs(a[i]-b[i]) + abs(a[i+1]-b[i+1]) + abs(a[i+2]-b[i+2]) > 75) differences++;
    }
    return differences < now.length / 4 / 200;
}

- (BOOL)wait:(dispatch_semaphore_t)ready seconds:(int)seconds {
    for (int i = 0; i < seconds * 10 && !self.stopped; i++) {
        if (!dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC))) return YES;
    }
    return NO;
}

// WindowServer, unlike SCShareableContent, guarantees front-to-back order.
// Retain identities and bounds with the image, not titles or excluded windows.
- (NSArray *)stackFor:(NSDictionary *)windows {
    NSArray *list = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly, 0));
    if (!list) return nil;
    NSMutableArray *stack = [NSMutableArray new];
    __block NSRunningApplication *front;
    mainThread(^{ front = NSWorkspace.sharedWorkspace.frontmostApplication; });
    BOOL first = YES;
    for (NSDictionary *info in list) {
        NSNumber *pid = info[(__bridge id)kCGWindowOwnerPID];
        if (pid.intValue == getpid() || [info[(__bridge id)kCGWindowLayer] intValue] ||
            [info[(__bridge id)kCGWindowAlpha] doubleValue] <= 0) continue;
        id geometry = info[(__bridge id)kCGWindowBounds];
        CGRect rect = bounds(info);
        if (!geometry || CGRectIsNull(rect) || !CGRectIntersectsRect(rect, self.area)) continue;
        BOOL top = first;
        first = NO;
        NSNumber *wid = info[(__bridge id)kCGWindowNumber];
        SCWindow *window = windows[wid];
        if (!window || window.owningApplication.processID != pid.intValue || protectedTitle(info[(__bridge id)kCGWindowName]) ||
            !CGRectEqualToRect(window.frame, rect) || ![info[(__bridge id)kCGWindowSharingState] intValue]) continue;
        NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid.intValue];
        if (!app.localizedName.length || excluded(app) || app.terminated ||
            ![app.bundleIdentifier isEqual:window.owningApplication.bundleIdentifier]) continue;
        BOOL keys = top && ([front isEqual:app] || front.processIdentifier == getpid());
        [stack addObject:@{@"id":wid, @"pid":pid, @"app":app, @"keys":@(keys),
                           (__bridge id)kCGWindowIsOnscreen:@YES,
                           (__bridge id)kCGWindowBounds:geometry}];
    }
    return stack;
}

- (NSString *)sources:(SCDisplay **)screen windows:(NSMutableDictionary *)windows {
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block SCShareableContent *content;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
                                               completionHandler:^(SCShareableContent *result, NSError *error) {
        if (!error) content = result;
        dispatch_semaphore_signal(ready);
    }];
    if (![self wait:ready seconds:6]) return self.stopped ? stopped : @"macOS took too long to list windows.";
    if (!content) {
        mainThread(^{ [self stop]; });
        return @"macOS couldn't list the desktop windows. Check Screen Recording and share again.";
    }
    for (SCDisplay *display in content.displays) {
        if (display.displayID == _displays[_display] && CGRectEqualToRect(display.frame, self.area)) *screen = display;
    }
    if (!*screen) {
        mainThread(^{ [self stop]; });
        return displayLost;
    }
    for (SCWindow *window in content.windows) {
        SCRunningApplication *app = window.owningApplication;
        if (!window.windowID || !window.onScreen || window.windowLayer || app.processID <= 0 ||
            app.processID == getpid() || !CGRectIntersectsRect(window.frame, self.area) ||
            sensitive(app.bundleIdentifier, app.applicationName) || protectedTitle(window.title)) continue;
        windows[@(window.windowID)] = window;
    }
    return [self checkDesktop];
}

// Never pass an empty inclusion list to a capture API. An empty display
// still needs a frame so the user can open an app or switch displays.
static id blankImage(size_t width, size_t height) {
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef ctx = CGBitmapContextCreate(NULL, width, height, 8, width * 4, space, kCGImageAlphaPremultipliedLast);
    CGColorSpaceRelease(space);
    if (!ctx) return nil;
    CGContextClearRect(ctx, CGRectMake(0, 0, (CGFloat)width, (CGFloat)height));
    id image = CFBridgingRelease(CGBitmapContextCreateImage(ctx));
    CGContextRelease(ctx);
    return image;
}

- (NSString *)capture:(CGRect)frame png:(NSData **)png {
    if (self.stopped) return stopped;
    SCContentFilter *filter = _filter;
    NSMutableDictionary *windows = nil;
    NSArray *stack = nil;
    if (_displayCount) {
        frame = self.area;
        SCDisplay *screen = nil;
        windows = [NSMutableDictionary new];
        NSString *error = [self checkDesktop] ?: [self sources:&screen windows:windows];
        if (error) return error;
        stack = [self stackFor:windows];
        if (!stack || (!png && ![_stack isEqual:stack])) return desktopChanged;
        if (stack.count) {
            NSMutableArray *include = [NSMutableArray new];
            for (NSDictionary *item in stack) {
                NSNumber *wid = item[@"id"];
                SCWindow *window = windows[wid];
                if (!window) return desktopChanged;
                [include addObject:window];
            }
            filter = [[SCContentFilter alloc] initWithDisplay:screen includingWindows:include];
            if (!filter || filter.includedWindows.count != include.count) return desktopChanged;
            NSArray *ids = [stack valueForKey:@"id"];
            for (SCWindow *window in filter.includedWindows) {
                if (![ids containsObject:@(window.windowID)]) return desktopChanged;
            }
            filter.includeMenuBar = NO;
        }
    } else if (_app.active && IsSecureEventInputEnabled()) return @"Finish secure input before sharing this window.";
    if (CGRectIsNull(frame)) return @"Show the shared window and try again.";
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    CGFloat limit = MIN(1600 / frame.size.width, 1400 / frame.size.height);
    CGFloat native = MAX(1, filter.pointPixelScale);
    CGFloat scale = MIN(native, limit);
    config.width = (size_t)MAX(1, round(frame.size.width * scale));
    config.height = (size_t)MAX(1, round(frame.size.height * scale));
    config.ignoreShadowsSingleWindow = YES;
    config.ignoreShadowsDisplay = YES;
    config.ignoreGlobalClipSingleWindow = YES;
    config.showsCursor = NO;
    config.includeChildWindows = NO;
    config.shouldBeOpaque = YES;
    config.scalesToFit = YES;
    config.preservesAspectRatio = NO;

    __block id result;
    __block NSInteger failure = 0;
    if (self.stopped) return stopped;
    if (_displayCount && !stack.count) result = blankImage(config.width, config.height);
    else {
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        [SCScreenshotManager captureImageWithFilter:filter configuration:config
                                 completionHandler:^(CGImageRef image, NSError *error) {
            result = (__bridge id)image;
            failure = error.code;
            dispatch_semaphore_signal(ready);
        }];
        if (![self wait:ready seconds:6]) return self.stopped ? stopped : @"macOS took too long to capture the image.";
    }
    if (failure == SCStreamErrorUserStopped || failure == SCStreamErrorSystemStoppedStream ||
        (_displayCount && failure == SCStreamErrorUserDeclined)) {
        mainThread(^{ [self stop]; });
    }
    if (self.stopped) return stopped;
    if (_displayCount) {
        NSString *error = [self checkDesktop];
        if (error) return error;
        if (![stack isEqual:[self stackFor:windows]]) return desktopChanged;
    } else if (_app.active && IsSecureEventInputEnabled()) return @"Finish secure input before sharing this window.";
    if (_displayCount && (failure || !result)) return @"macOS couldn't capture this display. Check Screen Recording and share again.";
    if (failure || !result)
        return @"macOS couldn't capture this window. Share it again or check Screen & System Audio Recording in Privacy & Security.";
    if (!CGRectEqualToRect(frame, self.area)) return changed;
    CGImageRef image = (__bridge CGImageRef)result;
    if (CGImageGetWidth(image) != config.width || CGImageGetHeight(image) != config.height)
        return @"macOS returned an unexpected window size.";
    NSData *pixels = sample(image);
    if (!png) return similar(_previous, pixels) ? nil : (_displayCount ? desktopChanged : changed);

    NSMutableData *data = [NSMutableData data];
    CGImageDestinationRef dest = CGImageDestinationCreateWithData((__bridge CFMutableDataRef)data,
                                                                 CFSTR("public.png"), 1, NULL);
    if (!dest) return @"Couldn't prepare the window image.";
    CGImageDestinationAddImage(dest, image, NULL);
    BOOL ok = CGImageDestinationFinalize(dest);
    CFRelease(dest);
    if (!ok || !pixels) return @"Couldn't prepare the window image.";
    if (self.stopped) return stopped;
    if (_displayCount) {
        NSString *error = [self checkDesktop];
        if (error) return error;
        _stack = stack;
    }
    _points = frame.size;
    _pixels = CGSizeMake(config.width, config.height);
    _previous = pixels;
    *png = data;
    return nil;
}

static AXUIElementRef element(id obj) {
    if (!obj || CFGetTypeID((__bridge CFTypeRef)obj) != AXUIElementGetTypeID()) return NULL;
    return (__bridge AXUIElementRef)obj;
}

static id attribute(id obj, CFStringRef key) {
    AXUIElementRef node = element(obj);
    if (!node) return nil;
    AXUIElementSetMessagingTimeout(node, 0.35f);
    CFTypeRef value = NULL;
    AXUIElementCopyAttributeValue(node, key, &value);
    return CFBridgingRelease(value);
}

static BOOL matches(id window, CGRect frame) {
    id pos = attribute(window, kAXPositionAttribute), size = attribute(window, kAXSizeAttribute);
    CGRect ax;
    return pos && size && CFGetTypeID((__bridge CFTypeRef)pos) == AXValueGetTypeID() &&
        CFGetTypeID((__bridge CFTypeRef)size) == AXValueGetTypeID() &&
        AXValueGetValue((__bridge AXValueRef)pos, kAXValueCGPointType, &ax.origin) &&
        AXValueGetValue((__bridge AXValueRef)size, kAXValueCGSizeType, &ax.size) && CGRectEqualToRect(frame, ax);
}

// Public AX has no window number. Require a unique match on both sides,
// then keep that AX object and check focus against it, never a window title.
- (id)findWindow {
    NSArray *windows = attribute(_axApp, kAXWindowsAttribute);
    if (![windows isKindOfClass:NSArray.class]) return nil;
    id selected = nil;
    for (id win in windows) {
        if (!matches(win, _frame)) continue;
        if (selected) return nil;
        selected = win;
    }
    pid_t pid;
    if (!selected || AXUIElementGetPid(element(selected), &pid) || pid != _pid ||
        ![attribute(selected, kAXSubroleAttribute) isEqual:(__bridge id)kAXStandardWindowSubrole] ||
        [attribute(selected, kAXModalAttribute) boolValue]) return nil;
    NSArray *list = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly, 0));
    BOOL found = NO;
    for (NSDictionary *info in list) {
        if ([info[(__bridge id)kCGWindowOwnerPID] intValue] != _pid || !CGRectEqualToRect(bounds(info), _frame))
            continue;
        if ([info[(__bridge id)kCGWindowNumber] unsignedIntValue] != _wid) return nil;
        found = YES;
    }
    return found ? selected : nil;
}

- (BOOL)safeElement:(id)node {
    pid_t pid;
    if (!element(node) || AXUIElementGetPid(element(node), &pid) || pid != _pid) return NO;
    if ([_axWindow isEqual:node]) return YES;
    id kind = attribute(node, kAXRoleAttribute);
    if (!kind || [kind isEqual:(__bridge id)kAXUnknownRole] || [kind isEqual:(__bridge id)kAXSecureTextFieldSubrole] ||
        ![_axWindow isEqual:attribute(node, kAXTopLevelUIElementAttribute)])
        return NO;
    CFTypeRef subrole = NULL;
    AXError result = AXUIElementCopyAttributeValue(element(node), kAXSubroleAttribute, &subrole);
    id role = CFBridgingRelease(subrole);
    return result == kAXErrorAttributeUnsupported || result == kAXErrorNoValue ||
        (result == kAXErrorSuccess && ![role isEqual:(__bridge id)kAXSecureTextFieldSubrole]);
}

- (NSString *)check {
    if (self.stopped) return stopped;
    if (_displayCount) {
        NSString *error = [self checkDesktop];
        if (error) return error;
        if (excluded(_app)) return desktopChanged;
    }
    if (IsSecureEventInputEnabled()) return secure;
    if (!CGRectEqualToRect(bounds(self.info), _frame)) return changed;
    CGEventSourceStateID hid = kCGEventSourceStateHIDSystemState;
    if (CGEventSourceSecondsSinceLastEventType(hid, kCGAnyInputEventType) < NSProcessInfo.processInfo.systemUptime - _started ||
        CGEventSourceButtonState(hid, kCGMouseButtonLeft) || CGEventSourceButtonState(hid, kCGMouseButtonRight) ||
        CGEventSourceButtonState(hid, kCGMouseButtonCenter) ||
        (CGEventSourceFlagsState(hid) & (kCGEventFlagMaskShift | kCGEventFlagMaskCommand |
                                        kCGEventFlagMaskControl | kCGEventFlagMaskAlternate))) return interrupted;
    return self.stopped ? stopped : nil;
}

- (CGPoint)absolute:(CGPoint)p {
    CGPoint origin = _displayCount ? self.area.origin : _frame.origin;
    return CGPointMake(origin.x + p.x, origin.y + p.y);
}

- (NSDictionary *)at:(CGPoint)p {
    for (NSDictionary *item in _stack) {
        if (CGRectContainsPoint(bounds(item), p)) return item;
    }
    return nil;
}

// Chat may be covering the app after an approval. Look past only our ordinary
// windows, never the Stop bar, a dialog, or another app missing from the image.
- (BOOL)desktopHit:(CGPoint)p {
    if ([[self at:p][@"id"] unsignedIntValue] != _wid) return NO;
    __block NSInteger hit = 0;
    mainThread(^{
        CGPoint point = NSMakePoint(p.x, flip(p.y));
        for (NSUInteger i = 0; i <= NSApp.windows.count; i++) {
            hit = [NSWindow windowNumberAtPoint:point belowWindowWithWindowNumber:hit];
            if (hit <= 0 || hit == self->_wid) break;
            NSWindow *own = [NSApp windowWithWindowNumber:hit];
            if (!own || own.level != 0 || [own isKindOfClass:NSPanel.class]) break;
        }
    });
    return hit == _wid;
}

- (NSString *)target:(Step)s {
    BOOL keys = s.action == GAType || s.action == GAPress;
    CGPoint p = [self absolute:s.start];
    NSDictionary *item = keys ? _stack.firstObject : [self at:p];
    if (keys && ![item[@"keys"] boolValue]) return @"Focus an app on this display and view it again before sending keys.";
    if (!item) return @"Choose a visible, ordinary app window on this display.";
    _wid = [item[@"id"] unsignedIntValue];
    _pid = [item[@"pid"] intValue];
    _app = item[@"app"];
    _frame = bounds(item);
    if (!keys && (![self desktopHit:p] || (s.action == GADrag && ![self desktopHit:[self absolute:s.end]])))
        return @"That point is covered or outside the original window. View the display again.";
    return [self check];
}

- (NSString *)prepare:(Step)s {
    if (self.stopped) return stopped;
    if (_displayCount) {
        NSString *problem = [self target:s];
        if (problem) return problem;
    } else if (!ga_window_accessibility()) {
        mainThread(^{
            if (self.stopped) return;
            if (!AXIsProcessTrusted()) {
                NSDictionary *options = @{(__bridge id)kAXTrustedCheckOptionPrompt: @YES};
                AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)options);
            } else CGRequestPostEventAccess();
        });
        return @"To control the window, allow gratefulagents in System Settings → Privacy & Security → Accessibility. Viewing and guidance don't need this.";
    }
    NSString *error = [self check];
    if (error) return error;
    _axApp = CFBridgingRelease(AXUIElementCreateApplication(_pid));
    _axWindow = [self findWindow];
    if (!_axWindow) return @"Can't identify a single standard window. Move it clear of other windows or use guidance.";
    error = [self check];
    if (error) return error;
    BOOL desktopKeys = _displayCount && (s.action == GAType || s.action == GAPress);
    if (desktopKeys && ![_axWindow isEqual:attribute(_axApp, kAXFocusedWindowAttribute)]) return focus;
    if ((s.foreground || desktopKeys) && (!_app.active || ![_axWindow isEqual:attribute(_axApp, kAXFocusedWindowAttribute)])) {
        mainThread(^{
            if ([self check]) return;
            if (desktopKeys && !NSApp.active) return;
            if (NSApp.active) {
                [NSApp yieldActivationToApplication:self->_app];
                [self->_app activateFromApplication:NSRunningApplication.currentApplication options:0];
            } else [self->_app activateWithOptions:0];
        });
        error = [self check];
        if (error) return error;
        if (!desktopKeys) AXUIElementPerformAction(element(_axWindow), kAXRaiseAction);
        [NSThread sleepForTimeInterval:0.18];
    }
    // Recheck what the user approved after any focus and layout changes.
    return [self check] ?: [self capture:_frame png:NULL];
}

- (NSString *)guard:(Step)s at:(CGPoint)p {
    BOOL keys = s.action == GAType || s.action == GAPress;
    if (self.stopped) return stopped;
    if (!matches(_axWindow, _frame)) return changed;
    if ((keys || s.foreground) && ![_axWindow isEqual:attribute(_axApp, kAXFocusedWindowAttribute)]) return focus;
    if (keys) {
        id field = attribute(_axApp, kAXFocusedUIElementAttribute);
        if (![self safeElement:field] || (s.action == GAType && [_axWindow isEqual:field]) ||
            (_field && ![_field isEqual:field])) return secure;
        _field = field;
    } else {
        if (!CGRectContainsPoint(_frame, p)) return changed;
        if (_displayCount && ![self desktopHit:p]) return desktopChanged;
        AXUIElementRef hit = NULL;
        AXUIElementCopyElementAtPosition(element(_axApp), (float)p.x, (float)p.y, &hit);
        if (![self safeElement:CFBridgingRelease(hit)]) return secure;
    }
    if (s.foreground || (_displayCount && keys)) {
        __block BOOL front;
        mainThread(^{
            front = [self->_app isEqual:NSWorkspace.sharedWorkspace.frontmostApplication] &&
                (keys || [NSWindow windowNumberAtPoint:NSMakePoint(p.x, flip(p.y))
                         belowWindowWithWindowNumber:0] == self->_wid);
        });
        if (!front) return @"The shared window isn't in front. Bring it forward and try again.";
    }
    return [self check];
}

// A nonactivating panel leaves the recipient's insertion point alone. There's
// no default button: pressing Return in the other app must never approve this.
- (NSString *)confirm:(NSString *)text {
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    mainThread(^{
        if (self.stopped) return;
        self->_answer = ready;
        NSPanel *prompt = panel(NSMakeRect(0, 0, 460, 236));
        self->_confirm = prompt;
        prompt.level = NSFloatingWindowLevel;
        prompt.hasShadow = YES;
        prompt.movableByWindowBackground = YES;
        NSView *body = prompt.contentView;
        body.wantsLayer = YES;
        body.layer.cornerRadius = 12;
        body.layer.backgroundColor = NSColor.windowBackgroundColor.CGColor;
        NSString *name = self->_displayCount ? self->_app.localizedName : self.name;
        NSTextField *title = [NSTextField labelWithString:[NSString stringWithFormat:@"Type this in %@?", name]];
        title.font = [NSFont boldSystemFontOfSize:15];
        title.frame = NSMakeRect(18, 196, 424, 22);
        [body addSubview:title];
        NSScrollView *scroll = NSTextView.scrollableTextView;
        scroll.frame = NSMakeRect(18, 58, 424, 126);
        NSTextView *preview = (NSTextView *)scroll.documentView;
        preview.editable = NO;
        preview.selectable = NO;
        preview.richText = NO;
        preview.textContainerInset = NSMakeSize(6, 8);
        preview.font = [NSFont monospacedSystemFontOfSize:13 weight:NSFontWeightRegular];
        preview.layoutManager.showsControlCharacters = YES;
        preview.string = text;
        [body addSubview:scroll];
        for (int i = 0; i < 2; i++) {
            NSButton *button = [NSButton buttonWithTitle:i ? @"Type" : @"Cancel" target:self action:@selector(answer:)];
            button.frame = NSMakeRect(258 + 94*i, 12, 96, 32);
            button.tag = i;
            [body addSubview:button];
        }
        [prompt center];
        [prompt orderFrontRegardless];
    });
    if (![self wait:ready seconds:120]) {
        if (self.stopped) return stopped;
        mainThread(^{ [self answer:nil]; });
        return @"Typing confirmation timed out. No text was sent.";
    }
    if (!_approved) return @"Typing cancelled. No text was sent.";
    _started = NSProcessInfo.processInfo.systemUptime;
    if (![_axWindow isEqual:[self findWindow]]) return focus;
    return [self check] ?: [self capture:_frame png:NULL];
}

- (NSString *)keys:(Step)s text:(NSString *)text source:(CGEventSourceRef)source {
    if (s.action == GAType && !s.reviewed) {
        NSString *error = [self guard:s at:CGPointZero] ?: [self confirm:text];
        if (error) return error;
    }
    NSUInteger offset = 0;
    do {
        NSString *error = [self guard:s at:CGPointZero];
        if (error) return error;
        CGEventRef down = CGEventCreateKeyboardEvent(source, s.key, true);
        CGEventRef up = CGEventCreateKeyboardEvent(source, s.key, false);
        if (down && up) {
            CGEventSetFlags(down, s.flags);
            CGEventSetFlags(up, s.flags);
            if (s.action == GAType) {
                // Quartz carries at most 20 UTF-16 units per event. Don't split a surrogate pair.
                UniChar chars[20];
                NSUInteger n = MIN(20U, text.length - offset);
                [text getCharacters:chars range:NSMakeRange(offset, n)];
                if (CFStringIsSurrogateHighCharacter(chars[n-1])) n--;
                if (!n) error = @"Invalid Unicode text.";
                CGEventKeyboardSetUnicodeString(down, n, chars);
                CGEventKeyboardSetUnicodeString(up, n, chars);
                offset += n;
            }
            if (self.stopped) error = stopped;
            if (!error) {
                // Modifiers are flags on this pair, never separate held keys.
                _sent = YES;
                CGEventPostToPid(_pid, down);
                CGEventPostToPid(_pid, up);
            }
        } else error = @"Couldn't prepare the keystroke.";
        if (down) CFRelease(down);
        if (up) CFRelease(up);
        if (error) return error;
    } while (s.action == GAType && offset < text.length);
    return nil;
}

- (void)post:(CGEventRef)event at:(CGPoint)p count:(int)count {
    CGEventSetLocation(event, p);
    CGEventSetFlags(event, 0);
    CGEventSetIntegerValueField(event, kCGMouseEventWindowUnderMousePointer, _wid);
    CGEventSetIntegerValueField(event, kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent, _wid);
    if (count) CGEventSetIntegerValueField(event, kCGMouseEventClickState, count);
    _sent = YES;
    CGEventPostToPid(_pid, event);
    CFRelease(event);
}

- (NSString *)mouse:(Step)s source:(CGEventSourceRef)source {
    CGPoint a = [self absolute:s.start];
    CGPoint b = [self absolute:s.end];
    NSString *error;
    if (s.action == GADrag && (error = [self guard:s at:b])) return error;
    for (int click = 1; click <= MAX(1, s.count); click++) {
        error = [self guard:s at:a];
        if (error) return error;
        if (s.action == GAMove || s.action == GAScroll) {
            CGEventRef event = s.action == GAMove ? CGEventCreateMouseEvent(source, kCGEventMouseMoved, a, 0)
                : CGEventCreateScrollWheelEvent2(source, kCGScrollEventUnitLine, 2, -s.dy, -s.dx, 0);
            if (!event) return @"Couldn't prepare the pointer event.";
            [self post:event at:a count:0];
            break;
        }
        CGEventType downs[] = { kCGEventLeftMouseDown, kCGEventRightMouseDown, kCGEventOtherMouseDown };
        CGEventType ups[] = { kCGEventLeftMouseUp, kCGEventRightMouseUp, kCGEventOtherMouseUp };
        CGEventRef down = CGEventCreateMouseEvent(source, downs[s.button], a, s.button);
        CGEventRef up = CGEventCreateMouseEvent(source, ups[s.button], a, s.button);
        if (!down || !up || self.stopped) {
            if (down) CFRelease(down);
            if (up) CFRelease(up);
            return self.stopped ? stopped : @"Couldn't prepare the click.";
        }
        [self post:down at:a count:click];
        CGPoint last = a;
        for (int i = 1; s.action == GADrag && i <= 12; i++) {
            [NSThread sleepForTimeInterval:0.012];
            CGPoint p = CGPointMake(a.x + (b.x-a.x)*i/12, a.y + (b.y-a.y)*i/12);
            error = [self guard:s at:p];
            if (error) break;
            CGEventRef move = CGEventCreateMouseEvent(source, kCGEventLeftMouseDragged, p, s.button);
            if (!move) { error = @"The drag was interrupted."; break; }
            CGEventSetIntegerValueField(move, kCGMouseEventDeltaX, lround(p.x-last.x));
            CGEventSetIntegerValueField(move, kCGMouseEventDeltaY, lround(p.y-last.y));
            [self post:move at:p count:click];
            last = p;
        }
        // Release even after Stop or a failed hit test, at the last checked position.
        if ([_app isEqual:[NSRunningApplication runningApplicationWithProcessIdentifier:_pid]])
            [self post:up at:last count:click];
        else CFRelease(up);
        if (error) return error;
        if (click < s.count) [NSThread sleepForTimeInterval:0.04];
    }
    return nil;
}

- (void)draw:(Step)s label:(NSString *)label {
    [self clear];
    if (self.stopped || s.action == GAClear || s.action >= GAType) return;
    // Indicate the target without moving the user's real pointer.
    if (s.action >= GAMove) s.action = s.action == GADrag ? GAArrow : GAPoint;
    NSRect rect = {CGPointZero, _frame.size};
    GAGuide *view = [[GAGuide alloc] initWithFrame:rect];
    view.step = s;
    view.label = label;
    _guide = panel(rect);
    _guide.ignoresMouseEvents = YES;
    _guide.hasShadow = NO;
    _guide.contentView = view;
    [self placeGuide:self.area];
}

- (NSString *)step:(NSDictionary *)args png:(NSData **)png {
    _sent = NO;
    _started = NSProcessInfo.processInfo.systemUptime;
    if (self.stopped) return stopped;
    Step s = {0};
    NSString *error = parse(args, _control, _displayCount != 0, _pixels, _points, &s);
    if (error) return error;
    if (_displayCount && (error = [self checkDesktop])) return error;
    if (s.action == GAView) {
        unsigned int old = _display;
        if (args[@"display"]) {
            double index = number(args[@"display"]);
            if (!(index >= 1 && index <= _displayCount && index == trunc(index))) return @"Choose an available display number.";
            _display = (unsigned int)index - 1;
            if (old != _display) mainThread(^{ [self clear]; });
        }
        error = [self capture:self.area png:png];
        if (error) _display = old;
        return error;
    }
    _frame = self.area;
    if (s.action != GAClear && (!_previous || !CGSizeEqualToSize(_frame.size, _points))) return changed;
    BOOL pointer = s.action >= GAMove && s.action <= GAScroll;
    NSString *label = pointer ? [args[@"action"] capitalizedString] : s.action == GAPoint ? args[@"label"] : nil;
    mainThread(^{ [self draw:s label:label]; });
    if (s.action == GAOpen) {
        _previous = nil;
        error = openApp(args[@"app"], ^NSString *{
            NSString *problem = [self checkDesktop];
            if (!problem) self->_sent = YES;
            return problem;
        });
        if (error) return error;
        [NSThread sleepForTimeInterval:0.30];
    } else if (s.action >= GAMove) {
        if (pointer) {
            [NSThread sleepForTimeInterval:0.30];
            // Remove the cue before checking the real window under this point.
            mainThread(^{ [self clear]; });
        }
        error = [self prepare:s];
        if (!error) {
            CGEventSourceRef source = CGEventSourceCreate(kCGEventSourceStatePrivate);
            if (!source) error = @"Couldn't prepare window input.";
            else {
                error = s.action == GAType || s.action == GAPress ? [self keys:s text:args[@"text"] source:source]
                                                                  : [self mouse:s source:source];
                CFRelease(source);
            }
        }
        _axWindow = _axApp = _field = nil;
        _previous = nil;
        if ((_displayCount || s.foreground) && error == interrupted) mainThread(^{ [self stop]; });
        if (error) return error;
        [NSThread sleepForTimeInterval:0.16];
    }
    return [self capture:self.area png:png];
}
@end

// Rust owns one retain until the last user of the handle drops it. Stop and
// polling must never queue behind a capture, an AX call or the main thread.
static atomic_bool busy;

static void *fail(char **error, NSString *message) {
    if (error) *error = strdup(message.UTF8String);
    return NULL;
}

// No Launch Services name search: match the actual filename, including case,
// and don't substitute a running copy from somewhere else.
static NSString *openApp(NSString *name, NSString *(^check)(void)) {
    if (!line(name, 80) || [name hasPrefix:@"."] || [name hasPrefix:@"-"] || [name containsString:@"/"] ||
        [name containsString:@":"] || [name containsString:@"\\"])
        return @"Give just the installed app's name, not a path or URL.";
    NSString *file = [name hasSuffix:@".app"] ? name : [name stringByAppendingString:@".app"];
    NSURL *url;
    for (NSString *dir in @[@"/Applications", @"/Applications/Utilities",
                            @"/System/Applications", @"/System/Applications/Utilities"]) {
        if (![[dir stringByResolvingSymlinksInPath] isEqual:dir]) continue;
        NSArray *entries = [NSFileManager.defaultManager contentsOfDirectoryAtPath:dir error:nil];
        if (![entries containsObject:file]) continue;
        if (url) return @"There is more than one app with that name.";
        url = [NSURL fileURLWithPath:[dir stringByAppendingPathComponent:file] isDirectory:YES];
    }
    // In a desktop share an already running app (e.g. Finder) can have a
    // different display name or location. Only activate it, never open its URL.
    NSRunningApplication *running = nil;
    if (!url && check) {
        __block NSArray *apps;
        mainThread(^{ apps = NSWorkspace.sharedWorkspace.runningApplications; });
        for (NSRunningApplication *app in apps) {
            if (![app.localizedName isEqual:name] || app.terminated || excluded(app)) continue;
            if (running) return @"There is more than one app with that name.";
            running = app;
            url = app.bundleURL;
        }
    }
    if (!url) return @"No app with that exact name was found in Applications or Utilities.";
    NSNumber *local;
    if (![url.path isEqual:url.URLByResolvingSymlinksInPath.path] ||
        ![url getResourceValue:&local forKey:NSURLVolumeIsLocalKey error:nil] || !local.boolValue)
        return @"Choose a local installed app, not a link.";
    NSBundle *bundle = [NSBundle bundleWithURL:url];
    NSString *bin = bundle.executableURL.URLByResolvingSymlinksInPath.path;
    if (![bin.stringByDeletingLastPathComponent isEqual:[url.path stringByAppendingPathComponent:@"Contents/MacOS"]] ||
        ![bundle.infoDictionary[@"CFBundlePackageType"] isEqual:@"APPL"] ||
        [bundle.infoDictionary[@"LSUIElement"] boolValue] || [bundle.infoDictionary[@"LSBackgroundOnly"] boolValue] ||
        sensitive(bundle.bundleIdentifier, file) || sensitive(bundle.bundleIdentifier, bundle.infoDictionary[@"CFBundleName"]))
        return @"This app can't be opened for window sharing.";

    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block BOOL opened;
    __block NSString *problem;
    mainThread(^{
        if (running && (running.terminated || excluded(running) || ![running.bundleIdentifier isEqual:bundle.bundleIdentifier])) {
            problem = @"The app is no longer available.";
            return;
        }
        if (check && (problem = check())) return;
        if (running) {
            if (GA_CAN_SHARE) [NSApp yieldActivationToApplication:running];
            opened = [running activateWithOptions:0];
            dispatch_semaphore_signal(ready);
            return;
        }
        NSWorkspaceOpenConfiguration *config = NSWorkspaceOpenConfiguration.configuration;
        config.activates = YES;
        config.createsNewApplicationInstance = NO;
        config.allowsRunningApplicationSubstitution = NO;
        config.addsToRecentItems = NO;
        config.promptsUserIfNeeded = NO;
        [NSWorkspace.sharedWorkspace openApplicationAtURL:url configuration:config
                                       completionHandler:^(NSRunningApplication *app, NSError *error) {
            opened = app && !error;
            dispatch_semaphore_signal(ready);
        }];
    });
    if (problem) return problem;
    if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_SEC)))
        return @"macOS hasn't confirmed that the app opened. Check before trying again.";
    return opened ? nil : @"macOS couldn't open this app.";
}

bool ga_window_open(const char *name, char **error) {
    @autoreleasepool {
        if (error) *error = NULL;
        NSString *problem = NSThread.isMainThread ? @"Can't wait for an app on the main thread."
            : openApp(name && strnlen(name, 256) < 256 ? [NSString stringWithUTF8String:name] : nil, nil);
        if (problem) fail(error, problem);
        return !problem;
    }
}

bool ga_window_available(void) {
    if (GA_CAN_SHARE) {
        return SCContentSharingPicker.class && SCScreenshotManager.class &&
            [SCContentFilter instancesRespondToSelector:@selector(includedWindows)];
    }
    return false;
}

void *ga_desktop_start(bool control, char **error) {
    @autoreleasepool {
        if (error) *error = NULL;
        if (GA_CAN_SHARE) {
            if (!ga_window_available() || !SCShareableContent.class)
                return fail(error, @"macOS desktop sharing isn't available.");
            if (atomic_exchange(&busy, true)) return fail(error, @"Finish the current share first.");
            GAWindow *session = [GAWindow new];
            NSString *problem = [session desktop:control];
            if (!problem) return (__bridge_retained void *)session;
            atomic_store(&busy, false);
            return fail(error, problem);
        }
        return fail(error, @"Desktop sharing needs macOS 15.2 or later.");
    }
}

unsigned int ga_desktop_displays(void *window) {
    if (GA_CAN_SHARE) return [(__bridge GAWindow *)window displayCount];
    return 0;
}

void *ga_window_pick(bool control, char **error) {
    @autoreleasepool {
        if (error) *error = NULL;
        if (GA_CAN_SHARE) {
            if (!ga_window_available()) return fail(error, @"The macOS window picker isn't available.");
            if (NSThread.isMainThread) return fail(error, @"Can't wait for a window on the main thread.");
            if (atomic_exchange(&busy, true)) return fail(error, @"Finish sharing the other window first.");
            GAWindow *session = [GAWindow new];
            NSString *problem = [session pick:control];
            if (session.name) return (__bridge_retained void *)session;
            atomic_store(&busy, false);
            return problem ? fail(error, problem) : NULL;
        }
        return fail(error, @"Window sharing needs macOS 15.2 or later.");
    }
}

char *ga_window_name(void *window) {
    @autoreleasepool {
        if (GA_CAN_SHARE) {
            if (window) return strdup([(__bridge GAWindow *)window name].UTF8String);
        }
        return NULL;
    }
}

bool ga_window_stopped(void *window) {
    if (GA_CAN_SHARE) return !window || [(__bridge GAWindow *)window stopped];
    return true;
}

void ga_window_stop(void *window) {
    if (GA_CAN_SHARE) {
        GAWindow *session = (__bridge GAWindow *)window;
        if (!session || session.stopped) return;
        session.stopped = YES;
        dispatch_async(dispatch_get_main_queue(), ^{ [session stop]; });
    }
}

void ga_window_close(void *window) {
    if (!window) return;
    @autoreleasepool {
        ga_window_stop(window);
        CFBridgingRelease(window);
        atomic_store(&busy, false);
    }
}

unsigned char *ga_window_step(void *window, const char *json, size_t *length, char **error) {
    @autoreleasepool {
        if (error) *error = NULL;
        if (length) *length = 0;
        if (!length || !json || strnlen(json, 65537) > 65536) return fail(error, @"Invalid window action.");
        if (ga_window_stopped(window)) return fail(error, stopped);
        if (NSThread.isMainThread) return fail(error, @"Can't wait for an image on the main thread.");
        if (GA_CAN_SHARE) {
            GAWindow *session = (__bridge GAWindow *)window;
            NSData *data = [NSData dataWithBytes:json length:strlen(json)];
            id args = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
            @synchronized (session) {
                NSData *png;
                NSString *problem = [session step:args png:&png];
                if (!problem && session.stopped) problem = stopped;
                if (problem) {
                    if (session.sent) problem = [NSString stringWithFormat:@"%@ %@", problem, uncertain];
                    return fail(error, problem);
                }
                unsigned char *copy = malloc(png.length);
                if (!copy) {
                    if (session.displayCount) ga_window_stop(window);
                    return fail(error, session.sent ? uncertain : @"Couldn't copy the window image.");
                }
                *length = png.length;
                memcpy(copy, png.bytes, *length);
                return copy;
            }
        }
        return fail(error, stopped);
    }
}
