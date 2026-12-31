// The Linux release build has Zig's Darwin C and Objective-C runtime headers,
// not Apple's SDK. Declare only the arm64 framework interfaces used here.
#import <dispatch/dispatch.h>
#import <objc/NSObject.h>
#include <math.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef double CGFloat, NSTimeInterval;
typedef unsigned short UniChar, unichar, CGKeyCode;
typedef struct CGPoint { CGFloat x, y; } CGPoint;
typedef struct CGSize { CGFloat width, height; } CGSize;
typedef struct CGRect { CGPoint origin; CGSize size; } CGRect, NSRect;
typedef struct _NSRange { NSUInteger location, length; } NSRange;
typedef struct { NSInteger major, minor, patch; } NSOperatingSystemVersion;

#define MIN(a,b) __extension__ ({ __auto_type x_ = (a); __auto_type y_ = (b); x_ < y_ ? x_ : y_; })
#define MAX(a,b) __extension__ ({ __auto_type x_ = (a); __auto_type y_ = (b); x_ > y_ ? x_ : y_; })
#define NSNotFound NSIntegerMax
#define NSCaseInsensitiveSearch 1
#define NSMakeRange(a,b) ((NSRange){a,b})
#define CGPointMake(x,y) ((CGPoint){x,y})
#define CGSizeMake(w,h) ((CGSize){w,h})
#define CGRectMake(x,y,w,h) ((CGRect){{x,y},{w,h}})
#define NSMakePoint CGPointMake
#define NSMakeSize CGSizeMake
#define NSMakeRect CGRectMake
static inline CGFloat NSWidth(NSRect r) { return r.size.width; }
static inline CGFloat NSMaxX(NSRect r) { return r.origin.x + r.size.width; }
static inline CGFloat NSMaxY(NSRect r) { return r.origin.y + r.size.height; }
static inline bool CGPointEqualToPoint(CGPoint a, CGPoint b) { return a.x == b.x && a.y == b.y; }
static inline bool CGSizeEqualToSize(CGSize a, CGSize b) { return a.width == b.width && a.height == b.height; }
static inline bool CFStringIsSurrogateHighCharacter(UniChar c) { return (c & 0xfc00) == 0xd800; }
extern NSRect NSInsetRect(NSRect, CGFloat, CGFloat);

// Foundation
@class NSArray, NSDictionary, NSError;
@interface NSString : NSObject
+ (instancetype)stringWithUTF8String:(const char *)s;
+ (instancetype)stringWithFormat:(NSString *)format, ...;
@property (readonly) const char *UTF8String;
@property (readonly) NSUInteger length;
@property (readonly) NSString *stringByDeletingLastPathComponent;
- (NSString *)stringByResolvingSymlinksInPath;
- (NSString *)stringByAppendingPathComponent:(NSString *)part;
- (NSString *)stringByAppendingString:(NSString *)part;
- (NSString *)capitalizedString;
- (NSString *)substringToIndex:(NSUInteger)i;
- (NSString *)substringWithRange:(NSRange)range;
- (NSArray *)componentsSeparatedByString:(NSString *)s;
- (BOOL)hasPrefix:(NSString *)s;
- (BOOL)hasSuffix:(NSString *)s;
- (BOOL)containsString:(NSString *)s;
- (NSRange)rangeOfString:(NSString *)s;
- (NSRange)rangeOfString:(NSString *)s options:(NSUInteger)options;
- (unichar)characterAtIndex:(NSUInteger)i;
- (void)getCharacters:(unichar *)chars range:(NSRange)range;
- (CGSize)sizeWithAttributes:(NSDictionary *)style;
- (void)drawInRect:(NSRect)r withAttributes:(NSDictionary *)style;
@end
@interface NSNumber : NSObject
+ (instancetype)numberWithInt:(int)i;
+ (instancetype)numberWithUnsignedInt:(unsigned int)i;
+ (instancetype)numberWithBool:(BOOL)b;
@property (readonly) unsigned short unsignedShortValue;
@property (readonly) unsigned int unsignedIntValue;
@property (readonly) int intValue;
@property (readonly) double doubleValue;
@property (readonly) BOOL boolValue;
@end
@interface NSArray<__covariant T> : NSObject
+ (instancetype)arrayWithObjects:(const id [])objects count:(NSUInteger)n;
- (NSUInteger)countByEnumeratingWithState:(void *)state objects:(id __unsafe_unretained [])objects count:(NSUInteger)n;
- (T)objectAtIndexedSubscript:(NSUInteger)i;
- (BOOL)containsObject:(T)object;
- (NSUInteger)indexOfObject:(T)object;
- (id)valueForKey:(NSString *)key;
@property (readonly) NSUInteger count;
@property (readonly) T firstObject, lastObject;
@end
@interface NSMutableArray<T> : NSArray<T>
- (void)addObject:(T)object;
@end
@interface NSDictionary : NSObject
+ (instancetype)dictionaryWithObjects:(const id [])objects forKeys:(const id [])keys count:(NSUInteger)n;
- (id)objectForKeyedSubscript:(id)key;
@end
@interface NSMutableDictionary : NSDictionary
- (void)setObject:(id)value forKeyedSubscript:(id)key;
@end
@interface NSMutableSet : NSObject
+ (instancetype)setWithObject:(id)object;
- (void)addObject:(id)object;
@property (readonly) NSArray *allObjects;
@end
@interface NSData : NSObject
+ (instancetype)data;
+ (instancetype)dataWithBytes:(const void *)bytes length:(NSUInteger)n;
@property (readonly) const void *bytes;
@property (readonly) NSUInteger length;
@end
@interface NSMutableData : NSData
+ (instancetype)dataWithLength:(NSUInteger)n;
@property (readonly) void *mutableBytes;
@end
@interface NSError : NSObject
@property (readonly) NSInteger code;
@end
@interface NSJSONSerialization : NSObject
+ (id)JSONObjectWithData:(NSData *)data options:(NSUInteger)opts error:(NSError **)error;
@end
extern NSString *const NSURLVolumeIsLocalKey;
@interface NSURL : NSObject
+ (instancetype)fileURLWithPath:(NSString *)path isDirectory:(BOOL)dir;
- (BOOL)getResourceValue:(out id *)value forKey:(NSString *)key error:(NSError **)error;
@property (readonly) NSString *path;
@property (readonly) NSURL *URLByResolvingSymlinksInPath;
@end
@interface NSBundle : NSObject
+ (instancetype)mainBundle;
+ (instancetype)bundleWithURL:(NSURL *)url;
@property (readonly) NSString *bundleIdentifier;
@property (readonly) NSURL *executableURL;
@property (readonly) NSDictionary *infoDictionary;
@end
@interface NSFileManager : NSObject
+ (instancetype)defaultManager;
- (NSArray *)contentsOfDirectoryAtPath:(NSString *)path error:(NSError **)error;
@end
@interface NSThread : NSObject
+ (BOOL)isMainThread;
+ (void)sleepForTimeInterval:(NSTimeInterval)seconds;
@end
@interface NSTimer : NSObject
+ (instancetype)scheduledTimerWithTimeInterval:(NSTimeInterval)t repeats:(BOOL)repeat block:(void (^)(NSTimer *))block;
- (void)invalidate;
@end
@interface NSProcessInfo : NSObject
+ (instancetype)processInfo;
- (BOOL)isOperatingSystemAtLeastVersion:(NSOperatingSystemVersion)version;
@property (readonly) NSTimeInterval systemUptime;
@end

// The Linux linker doesn't have clang's Darwin runtime for @available.
#define GA_WINDOW_API
#define GA_CAN_SHARE [NSProcessInfo.processInfo isOperatingSystemAtLeastVersion:(NSOperatingSystemVersion){15,2,0}]

// AppKit
enum {
    NSApplicationActivationPolicyRegular = 0, NSBackingStoreBuffered = 2,
    NSWindowStyleMaskNonactivatingPanel = 1 << 7, NSWindowAbove = 1,
    NSWindowCollectionBehaviorCanJoinAllSpaces = 1, NSWindowCollectionBehaviorIgnoresCycle = 1 << 6,
    NSWindowCollectionBehaviorFullScreenAuxiliary = 1 << 8,
    NSFloatingWindowLevel = 3, NSStatusWindowLevel = 25,
    NSLineCapStyleRound = 1, NSLineBreakByTruncatingTail = 4, NSEventMaskKeyDown = 1 << 10,
};
typedef struct CGColor *CGColorRef;
typedef struct __CGEvent *CGEventRef;
extern NSString *const NSAppearanceNameDarkAqua, *const NSForegroundColorAttributeName, *const NSFontAttributeName;
extern const CGFloat NSFontWeightSemibold, NSFontWeightMedium, NSFontWeightRegular;
@interface NSColor : NSObject
+ (instancetype)clearColor;
+ (instancetype)blackColor;
+ (instancetype)whiteColor;
+ (instancetype)windowBackgroundColor;
+ (instancetype)colorWithWhite:(CGFloat)w alpha:(CGFloat)a;
+ (instancetype)colorWithSRGBRed:(CGFloat)r green:(CGFloat)g blue:(CGFloat)b alpha:(CGFloat)a;
- (instancetype)colorWithAlphaComponent:(CGFloat)a;
- (void)setFill;
- (void)setStroke;
@property (readonly) CGColorRef CGColor;
@end
@interface NSFont : NSObject
+ (instancetype)systemFontOfSize:(CGFloat)size weight:(CGFloat)weight;
+ (instancetype)boldSystemFontOfSize:(CGFloat)size;
+ (instancetype)monospacedSystemFontOfSize:(CGFloat)size weight:(CGFloat)weight;
@end
@interface NSBezierPath : NSObject
+ (instancetype)bezierPath;
+ (instancetype)bezierPathWithRoundedRect:(NSRect)rect xRadius:(CGFloat)x yRadius:(CGFloat)y;
+ (instancetype)bezierPathWithOvalInRect:(NSRect)rect;
- (void)moveToPoint:(CGPoint)point;
- (void)lineToPoint:(CGPoint)point;
- (void)fill;
- (void)stroke;
@property NSInteger lineCapStyle;
@property CGFloat lineWidth;
@end
@interface CALayer : NSObject
@property CGFloat cornerRadius;
@property CGColorRef backgroundColor;
@end
@interface NSView : NSObject
- (instancetype)initWithFrame:(NSRect)frame;
- (void)addSubview:(NSView *)view;
@property NSRect frame, bounds;
@property BOOL wantsLayer;
@property (readonly) CALayer *layer;
@property (copy) NSString *toolTip;
@end
@interface NSTextField : NSView
+ (instancetype)labelWithString:(NSString *)text;
- (void)sizeToFit;
@property (strong) NSFont *font;
@property NSUInteger lineBreakMode;
@end
@interface NSButton : NSView
+ (instancetype)buttonWithTitle:(NSString *)title target:(id)target action:(SEL)action;
@property NSInteger tag;
@end
@interface NSScrollView : NSView
@property (readonly) NSView *documentView;
@end
@interface NSLayoutManager : NSObject
@property BOOL showsControlCharacters;
@end
@interface NSTextView : NSView
+ (NSScrollView *)scrollableTextView;
@property BOOL editable, selectable, richText;
@property CGSize textContainerInset;
@property (strong) NSFont *font;
@property (readonly) NSLayoutManager *layoutManager;
@property (copy) NSString *string;
@end
@interface NSAppearance : NSObject
+ (instancetype)appearanceNamed:(NSString *)name;
@end
@interface NSScreen : NSObject
+ (instancetype)mainScreen;
+ (NSArray<NSScreen *> *)screens;
@property (readonly) NSRect frame, visibleFrame;
@end
@interface NSWindow : NSObject
+ (NSInteger)windowNumberAtPoint:(CGPoint)p belowWindowWithWindowNumber:(NSInteger)window;
- (instancetype)initWithContentRect:(NSRect)rect styleMask:(NSUInteger)style backing:(NSUInteger)backing defer:(BOOL)defer;
- (void)orderOut:(id)sender;
- (void)orderFrontRegardless;
- (void)orderWindow:(NSInteger)order relativeTo:(NSInteger)window;
- (void)setFrameOrigin:(CGPoint)p;
- (void)center;
@property BOOL releasedWhenClosed, canHide, hidesOnDeactivate, opaque, hasShadow, movableByWindowBackground, ignoresMouseEvents;
@property NSUInteger collectionBehavior;
@property NSInteger level;
@property (readonly) NSRect frame;
@property (strong) NSView *contentView;
@property (strong) NSAppearance *appearance;
@property (strong) NSColor *backgroundColor;
@end
@interface NSPanel : NSWindow
@end
@interface NSEvent : NSObject
+ (id)addLocalMonitorForEventsMatchingMask:(NSUInteger)mask handler:(NSEvent *(^)(NSEvent *))handler;
+ (id)addGlobalMonitorForEventsMatchingMask:(NSUInteger)mask handler:(void (^)(NSEvent *))handler;
+ (void)removeMonitor:(id)monitor;
@property (readonly) BOOL isARepeat;
@property (readonly) unsigned short keyCode;
@property (readonly) NSTimeInterval timestamp;
@property (readonly) CGEventRef CGEvent;
@end
@interface NSRunningApplication : NSObject
+ (instancetype)currentApplication;
+ (instancetype)runningApplicationWithProcessIdentifier:(pid_t)pid;
- (BOOL)activateWithOptions:(NSUInteger)opts;
- (BOOL)activateFromApplication:(NSRunningApplication *)app options:(NSUInteger)opts;
@property (readonly, getter=isTerminated) BOOL terminated;
@property (readonly, getter=isActive) BOOL active;
@property (readonly) pid_t processIdentifier;
@property (readonly) NSInteger activationPolicy;
@property (readonly) NSString *bundleIdentifier, *localizedName;
@property (readonly) NSURL *bundleURL;
@end
@interface NSApplication : NSObject
- (void)yieldActivationToApplication:(NSRunningApplication *)app;
- (NSWindow *)windowWithWindowNumber:(NSInteger)number;
@property (readonly, getter=isActive) BOOL active;
@property (readonly) NSArray *windows;
@end
extern NSApplication *NSApp;
@interface NSWorkspaceOpenConfiguration : NSObject
+ (instancetype)configuration;
@property BOOL activates, createsNewApplicationInstance;
@property BOOL allowsRunningApplicationSubstitution, addsToRecentItems, promptsUserIfNeeded;
@end
@interface NSWorkspace : NSObject
+ (instancetype)sharedWorkspace;
- (void)openApplicationAtURL:(NSURL *)url configuration:(NSWorkspaceOpenConfiguration *)config
           completionHandler:(void (^)(NSRunningApplication *, NSError *))handler;
@property (readonly) NSRunningApplication *frontmostApplication;
@property (readonly) NSArray *runningApplications;
@end

// Core Foundation, Core Graphics and ImageIO
typedef const void *CFTypeRef, *CFStringRef, *CFDictionaryRef;
typedef void *CFMutableDataRef;
typedef struct CGImage *CGImageRef;
typedef struct CGColorSpace *CGColorSpaceRef;
typedef struct CGContext *CGContextRef;
typedef struct CGImageDestination *CGImageDestinationRef;
typedef uint32_t CGWindowID, CGMouseButton, CGEventType, CGDirectDisplayID;
typedef uint64_t CGEventFlags;
typedef int32_t CGEventSourceStateID;
typedef struct __CGEventSource *CGEventSourceRef;
#define CFBridgingRelease(value) ((__bridge_transfer id)(value))
#define CFSTR(value) ((__bridge CFStringRef)@value)
extern unsigned long CFGetTypeID(CFTypeRef), CFBooleanGetTypeID(void);
extern void CFRelease(CFTypeRef);
extern const CGPoint CGPointZero;
extern const CGRect CGRectNull;
extern CGFloat CGRectGetMaxY(CGRect);
extern bool CGRectIsNull(CGRect), CGRectIsInfinite(CGRect), CGRectIsEmpty(CGRect);
extern bool CGRectEqualToRect(CGRect, CGRect), CGRectContainsPoint(CGRect, CGPoint);
extern bool CGRectIntersectsRect(CGRect, CGRect);
extern bool CGRectMakeWithDictionaryRepresentation(CFDictionaryRef, CGRect *);
extern const CFStringRef kCGWindowNumber, kCGWindowOwnerPID, kCGWindowLayer, kCGWindowBounds, kCGWindowIsOnscreen;
extern const CFStringRef kCGWindowAlpha, kCGWindowName, kCGWindowSharingState;
extern CFTypeRef CGWindowListCopyWindowInfo(uint32_t, CGWindowID);
extern int32_t CGGetActiveDisplayList(uint32_t, CGDirectDisplayID *, uint32_t *);
extern CGRect CGDisplayBounds(CGDirectDisplayID);
extern double CGDisplayRotation(CGDirectDisplayID);
extern CFDictionaryRef CGSessionCopyCurrentDictionary(void);
#define kCGSessionOnConsoleKey CFSTR("kCGSSessionOnConsoleKey")
#define kCGSessionUserIDKey CFSTR("kCGSSessionUserIDKey")
#define kCGSessionLoginDoneKey CFSTR("kCGSessionLoginDoneKey")
extern const CFStringRef kCGColorSpaceSRGB;
extern CGColorSpaceRef CGColorSpaceCreateWithName(CFStringRef);
extern void CGColorSpaceRelease(CGColorSpaceRef);
extern CGContextRef CGBitmapContextCreate(void *, size_t, size_t, size_t, size_t, CGColorSpaceRef, uint32_t);
extern CGImageRef CGBitmapContextCreateImage(CGContextRef);
extern void CGContextClearRect(CGContextRef, CGRect);
extern void CGContextDrawImage(CGContextRef, CGRect, CGImageRef);
extern void CGContextRelease(CGContextRef);
extern size_t CGImageGetWidth(CGImageRef), CGImageGetHeight(CGImageRef);
extern CGImageDestinationRef CGImageDestinationCreateWithData(CFMutableDataRef, CFStringRef, size_t, CFDictionaryRef);
extern void CGImageDestinationAddImage(CGImageDestinationRef, CGImageRef, CFDictionaryRef);
extern bool CGImageDestinationFinalize(CGImageDestinationRef);
enum {
    kCGWindowListOptionOnScreenOnly = 1, kCGWindowListOptionIncludingWindow = 8, kCGImageAlphaPremultipliedLast = 1,
    kCGEventSourceStatePrivate = -1, kCGEventSourceStateHIDSystemState = 1,
    kCGMouseButtonLeft = 0, kCGMouseButtonRight = 1, kCGMouseButtonCenter = 2,
    kCGEventLeftMouseDown = 1, kCGEventLeftMouseUp = 2, kCGEventRightMouseDown = 3, kCGEventRightMouseUp = 4,
    kCGEventMouseMoved = 5, kCGEventLeftMouseDragged = 6, kCGEventOtherMouseDown = 25, kCGEventOtherMouseUp = 26,
    kCGScrollEventUnitLine = 1, kCGMouseEventClickState = 1, kCGMouseEventDeltaX = 4, kCGMouseEventDeltaY = 5,
    kCGEventSourceUnixProcessID = 41, kCGMouseEventWindowUnderMousePointer = 91,
    kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent = 92,
    kCGEventFlagMaskShift = 1 << 17, kCGEventFlagMaskControl = 1 << 18,
    kCGEventFlagMaskAlternate = 1 << 19, kCGEventFlagMaskCommand = 1 << 20,
};
#define kCGAnyInputEventType UINT32_MAX
extern bool CGPreflightScreenCaptureAccess(void), CGRequestScreenCaptureAccess(void);
extern bool CGPreflightListenEventAccess(void), CGPreflightPostEventAccess(void), CGRequestPostEventAccess(void);
extern double CGEventSourceSecondsSinceLastEventType(CGEventSourceStateID, CGEventType);
extern bool CGEventSourceButtonState(CGEventSourceStateID, CGMouseButton);
extern CGEventFlags CGEventSourceFlagsState(CGEventSourceStateID);
extern CGEventSourceRef CGEventSourceCreate(CGEventSourceStateID);
extern CGEventRef CGEventCreateKeyboardEvent(CGEventSourceRef, CGKeyCode, bool);
extern CGEventRef CGEventCreateMouseEvent(CGEventSourceRef, CGEventType, CGPoint, CGMouseButton);
extern CGEventRef CGEventCreateScrollWheelEvent2(CGEventSourceRef, uint32_t, uint32_t, int32_t, int32_t, int32_t);
extern void CGEventSetFlags(CGEventRef, CGEventFlags);
extern void CGEventSetLocation(CGEventRef, CGPoint);
extern void CGEventKeyboardSetUnicodeString(CGEventRef, size_t, const UniChar *);
extern void CGEventSetIntegerValueField(CGEventRef, uint32_t, int64_t);
extern int64_t CGEventGetIntegerValueField(CGEventRef, uint32_t);
extern void CGEventPostToPid(pid_t, CGEventRef);

// Accessibility and Carbon
typedef struct __AXUIElement *AXUIElementRef;
typedef struct __AXValue *AXValueRef;
typedef int32_t AXError;
enum {
    kAXErrorSuccess = 0, kAXErrorAttributeUnsupported = -25205, kAXErrorNoValue = -25212,
    kAXValueCGPointType = 1, kAXValueCGSizeType = 2,
};
#define kAXPositionAttribute CFSTR("AXPosition")
#define kAXSizeAttribute CFSTR("AXSize")
#define kAXWindowsAttribute CFSTR("AXWindows")
#define kAXSubroleAttribute CFSTR("AXSubrole")
#define kAXStandardWindowSubrole CFSTR("AXStandardWindow")
#define kAXModalAttribute CFSTR("AXModal")
#define kAXRoleAttribute CFSTR("AXRole")
#define kAXUnknownRole CFSTR("AXUnknown")
#define kAXSecureTextFieldSubrole CFSTR("AXSecureTextField")
#define kAXTopLevelUIElementAttribute CFSTR("AXTopLevelUIElement")
#define kAXFocusedWindowAttribute CFSTR("AXFocusedWindow")
#define kAXFocusedUIElementAttribute CFSTR("AXFocusedUIElement")
#define kAXRaiseAction CFSTR("AXRaise")
extern const CFStringRef kAXTrustedCheckOptionPrompt;
extern unsigned char AXIsProcessTrusted(void), AXIsProcessTrustedWithOptions(CFDictionaryRef);
extern unsigned long AXUIElementGetTypeID(void), AXValueGetTypeID(void);
extern AXUIElementRef AXUIElementCreateApplication(pid_t);
extern AXError AXUIElementGetPid(AXUIElementRef, pid_t *);
extern AXError AXUIElementPerformAction(AXUIElementRef, CFStringRef);
extern AXError AXUIElementSetMessagingTimeout(AXUIElementRef, float);
extern AXError AXUIElementCopyAttributeValue(AXUIElementRef, CFStringRef, CFTypeRef *);
extern AXError AXUIElementCopyElementAtPosition(AXUIElementRef, float, float, AXUIElementRef *);
extern unsigned char AXValueGetValue(AXValueRef, uint32_t, void *);
extern unsigned char IsSecureEventInputEnabled(void);
enum {
    kVK_ANSI_A = 0, kVK_ANSI_S, kVK_ANSI_D, kVK_ANSI_F, kVK_ANSI_H, kVK_ANSI_G, kVK_ANSI_Z, kVK_ANSI_X,
    kVK_ANSI_C, kVK_ANSI_V, kVK_ANSI_B = 11, kVK_ANSI_Q, kVK_ANSI_W, kVK_ANSI_E, kVK_ANSI_R,
    kVK_ANSI_Y, kVK_ANSI_T, kVK_ANSI_1, kVK_ANSI_2, kVK_ANSI_3, kVK_ANSI_4, kVK_ANSI_6, kVK_ANSI_5,
    kVK_ANSI_Equal, kVK_ANSI_9, kVK_ANSI_7, kVK_ANSI_Minus, kVK_ANSI_8, kVK_ANSI_0, kVK_ANSI_RightBracket,
    kVK_ANSI_O, kVK_ANSI_U, kVK_ANSI_LeftBracket, kVK_ANSI_I, kVK_ANSI_P, kVK_Return, kVK_ANSI_L,
    kVK_ANSI_J, kVK_ANSI_Quote, kVK_ANSI_K, kVK_ANSI_Semicolon, kVK_ANSI_Backslash, kVK_ANSI_Comma,
    kVK_ANSI_Slash, kVK_ANSI_N, kVK_ANSI_M, kVK_ANSI_Period, kVK_Tab, kVK_Space, kVK_ANSI_Grave,
    kVK_Delete, kVK_Escape = 53, kVK_Home = 115, kVK_PageUp, kVK_ForwardDelete, kVK_End = 119, kVK_PageDown = 121,
    kVK_LeftArrow = 123, kVK_RightArrow, kVK_DownArrow, kVK_UpArrow,
};

// ScreenCaptureKit is absent on macOS 12.0. Keep every class reference weak.
enum {
    SCContentSharingPickerModeSingleWindow = 1, SCShareableContentStyleWindow = 1,
    SCStreamErrorUserDeclined = -3801, SCStreamErrorUserStopped = -3817, SCStreamErrorSystemStoppedStream = -3821,
};
@class SCStream, SCContentSharingPicker, SCContentFilter;
@protocol SCContentSharingPickerObserver <NSObject>
- (void)contentSharingPicker:(SCContentSharingPicker *)picker didCancelForStream:(SCStream *)stream;
- (void)contentSharingPicker:(SCContentSharingPicker *)picker didUpdateWithFilter:(SCContentFilter *)filter
                  forStream:(SCStream *)stream;
- (void)contentSharingPickerStartDidFailWithError:(NSError *)error;
@end
__attribute__((weak_import))
@interface SCRunningApplication : NSObject
@property (readonly) pid_t processID;
@property (readonly) NSString *applicationName, *bundleIdentifier;
@end
__attribute__((weak_import))
@interface SCWindow : NSObject
@property (readonly) CGWindowID windowID;
@property (readonly) SCRunningApplication *owningApplication;
@property (readonly) NSString *title;
@property (readonly) CGRect frame;
@property (readonly) NSInteger windowLayer;
@property (readonly, getter=isOnScreen) BOOL onScreen;
@end
__attribute__((weak_import))
@interface SCDisplay : NSObject
@property (readonly) CGDirectDisplayID displayID;
@property (readonly) CGRect frame;
@end
__attribute__((weak_import))
@interface SCShareableContent : NSObject
+ (void)getShareableContentExcludingDesktopWindows:(BOOL)exclude onScreenWindowsOnly:(BOOL)visible
                                 completionHandler:(void (^)(SCShareableContent *, NSError *))handler;
@property (readonly) NSArray<SCDisplay *> *displays;
@property (readonly) NSArray<SCWindow *> *windows;
@end
__attribute__((weak_import))
@interface SCContentFilter : NSObject
- (instancetype)initWithDisplay:(SCDisplay *)display includingWindows:(NSArray<SCWindow *> *)windows;
@property BOOL includeMenuBar;
@property (readonly) NSInteger style;
@property (readonly) float pointPixelScale;
@property (readonly) NSArray<SCWindow *> *includedWindows;
@end
__attribute__((weak_import))
@interface SCContentSharingPickerConfiguration : NSObject
@property NSUInteger allowedPickerModes;
@property BOOL allowsChangingSelectedContent;
@property (copy) NSArray *excludedBundleIDs, *excludedWindowIDs;
@end
__attribute__((weak_import))
@interface SCContentSharingPicker : NSObject
+ (instancetype)sharedPicker;
- (void)addObserver:(id<SCContentSharingPickerObserver>)observer;
- (void)removeObserver:(id<SCContentSharingPickerObserver>)observer;
- (void)presentPickerUsingContentStyle:(NSInteger)style;
@property BOOL active;
@property (strong) SCContentSharingPickerConfiguration *defaultConfiguration;
@property (strong) NSNumber *maximumStreamCount;
@end
__attribute__((weak_import))
@interface SCStreamConfiguration : NSObject
@property size_t width, height;
@property BOOL ignoreShadowsSingleWindow, ignoreGlobalClipSingleWindow, showsCursor, includeChildWindows, ignoreShadowsDisplay;
@property BOOL shouldBeOpaque, scalesToFit, preservesAspectRatio;
@end
__attribute__((weak_import))
@interface SCScreenshotManager : NSObject
+ (void)captureImageWithFilter:(SCContentFilter *)filter configuration:(SCStreamConfiguration *)config
             completionHandler:(void (^)(CGImageRef, NSError *))handler;
@end
