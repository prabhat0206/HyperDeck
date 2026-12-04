#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ServiceManagement/ServiceManagement.h>
#include <dispatch/dispatch.h>
#include <malloc/malloc.h>
#include <pthread.h>
#include <string.h>

typedef void (*pb_menubar_cb_t)(int tag, void *ctx);
typedef int (*pb_menubar_poll_t)(int *out_connected, void *ctx);

@interface PBMenuDelegate : NSObject <NSApplicationDelegate>
@property (nonatomic, assign) pb_menubar_cb_t callback;
@property (nonatomic, assign) pb_menubar_poll_t pollFn;
@property (nonatomic, assign) void *ctx;
@property (nonatomic, retain) NSMenu *menu;
@property (nonatomic, retain) NSMenuItem *statusItem;
@property (nonatomic, retain) NSTimer *pollTimer;
@property (nonatomic, assign) int lastConn;
@property (nonatomic, assign) int quitRequested;
@property (nonatomic, assign) int stopped;
- (void)menuClicked:(id)sender;
- (void)closeMenu:(id)sender;
- (void)onPollTimer:(NSTimer *)timer;
- (void)stopRunLoop;
@end

static pthread_mutex_t g_menubar_lock = PTHREAD_MUTEX_INITIALIZER;
static PBMenuDelegate *g_active_delegate = nil;

@implementation PBMenuDelegate
- (void)dealloc {
    [_pollTimer invalidate];
    [_pollTimer release];
    [_statusItem release];
    [_menu release];
    [super dealloc];
}
- (void)menuClicked:(id)sender {
    if (self.callback && [sender isKindOfClass:[NSMenuItem class]]) {
        int tag = (int)[(NSMenuItem *)sender tag];
        self.callback(tag, self.ctx);
    }
}
- (void)closeMenu:(id)sender {
    (void)sender;
    if (self.menu) {
        [self.menu cancelTracking];
    }
}
- (void)onPollTimer:(NSTimer *)timer {
    (void)timer;
    @autoreleasepool {
        if (self.stopped) {
            return;
        }
        int connected = 0;
        int should_stop = self.pollFn ? self.pollFn(&connected, self.ctx) : 1;
        if (should_stop) {
            [self stopRunLoop];
            return;
        }
        if (connected != self.lastConn && self.statusItem) {
            self.lastConn = connected;
            [self.statusItem setTitle:(connected ? @"Phone connected" : @"Waiting for a phone…")];
        }
    }
}
- (void)stopRunLoop {
    if (self.stopped) {
        return;
    }
    self.stopped = 1;
    if (self.pollTimer) {
        [self.pollTimer invalidate];
        self.pollTimer = nil;
    }
    if (self.menu) {
        [self.menu cancelTracking];
    }
    NSApplication *app = [NSApplication sharedApplication];
    [app stop:nil];
    NSEvent *wake = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                       location:NSZeroPoint
                                  modifierFlags:0
                                      timestamp:0
                                   windowNumber:0
                                        context:nil
                                        subtype:0
                                          data1:0
                                          data2:0];
    if (wake) {
        [app postEvent:wake atStart:YES];
    }
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    self.quitRequested = 1;
    if (self.callback) {
        self.callback(5, self.ctx);
    }
    [self stopRunLoop];
    return NSTerminateCancel;
}
- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    (void)sender;
    (void)flag;
    if (self.callback) {
        self.callback(1, self.ctx);
    }
    return NO;
}
@end

int pb_menubar_can_run(void) {
    if (pthread_main_np() == 0) {
        return 0;
    }
    CFDictionaryRef sess = CGSessionCopyCurrentDictionary();
    if (!sess) {
        return 0;
    }
    CFRelease(sess);
    return 1;
}

void pb_menubar_stop(void) {
    pthread_mutex_lock(&g_menubar_lock);
    PBMenuDelegate *del = g_active_delegate ? [g_active_delegate retain] : nil;
    pthread_mutex_unlock(&g_menubar_lock);
    if (!del) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            [del stopRunLoop];
            [del release];
        }
    });
}

size_t pb_malloc_trim(void) {
    return malloc_zone_pressure_relief(NULL, 0);
}

static NSImage *pb_create_menubar_icon(void) {
    NSImage *img = [NSImage imageWithSize:NSMakeSize(18.0, 18.0)
                                  flipped:NO
                           drawingHandler:^BOOL(NSRect dstRect) {
        (void)dstRect;
        NSGraphicsContext *ctx = [NSGraphicsContext currentContext];
        [ctx saveGraphicsState];

        [[NSColor blackColor] setFill];
        NSBezierPath *outer = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(1.5, 1.5, 15.0, 15.0)
                                                              xRadius:3.8
                                                              yRadius:3.8];
        [outer fill];

        [ctx setCompositingOperation:NSCompositingOperationClear];
        NSBezierPath *leftLeg = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(4.3, 4.3, 2.5, 9.4)
                                                                xRadius:1.25
                                                                yRadius:1.25];
        [leftLeg fill];

        NSBezierPath *rightLeg = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(11.2, 4.3, 2.5, 9.4)
                                                                 xRadius:1.25
                                                                 yRadius:1.25];
        [rightLeg fill];

        NSBezierPath *bridge = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(5.6, 7.6, 6.8, 2.8)
                                                               xRadius:1.4
                                                               yRadius:1.4];
        [bridge fill];

        [ctx restoreGraphicsState];
        return YES;
    }];
    if (img) {
        [img setTemplate:YES];
        [img setAccessibilityDescription:@"HyperDeck"];
    }
    return img;
}

void pb_menubar_run(
    const char *version_utf8,
    pb_menubar_cb_t callback,
    pb_menubar_poll_t poll_fn,
    void *ctx
) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];

        PBMenuDelegate *del = [[PBMenuDelegate alloc] init];
        del.callback = callback;
        del.pollFn = poll_fn;
        del.ctx = ctx;
        del.lastConn = -1;
        [app setDelegate:del];

        NSMenu *menu = [[NSMenu alloc] init];
        [menu setAutoenablesItems:NO];
        del.menu = menu;

        NSString *verTitle = version_utf8
            ? [NSString stringWithFormat:@"HyperDeck %s", version_utf8]
            : @"HyperDeck";
        NSMenuItem *hdrItem = [[NSMenuItem alloc] initWithTitle:verTitle action:nil keyEquivalent:@""];
        [hdrItem setEnabled:NO];
        [menu addItem:hdrItem];
        [hdrItem release];

        NSMenuItem *statusItem = [[NSMenuItem alloc] initWithTitle:@"Waiting for a phone…" action:nil keyEquivalent:@""];
        [statusItem setEnabled:NO];
        [menu addItem:statusItem];
        del.statusItem = statusItem;
        [statusItem release];
        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *openItem = [[NSMenuItem alloc] initWithTitle:@"Open Settings" action:@selector(menuClicked:) keyEquivalent:@","];
        [openItem setTag:1];
        [openItem setTarget:del];
        [menu addItem:openItem];
        [openItem release];

        NSMenuItem *restartItem = [[NSMenuItem alloc] initWithTitle:@"Restart Agent" action:@selector(menuClicked:) keyEquivalent:@""];
        [restartItem setTag:2];
        [restartItem setTarget:del];
        [menu addItem:restartItem];
        [restartItem release];
        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *logItem = [[NSMenuItem alloc] initWithTitle:@"Show Log" action:@selector(menuClicked:) keyEquivalent:@""];
        [logItem setTag:3];
        [logItem setTarget:del];
        [menu addItem:logItem];
        [logItem release];

        NSMenuItem *cfgItem = [[NSMenuItem alloc] initWithTitle:@"Open Config Folder" action:@selector(menuClicked:) keyEquivalent:@""];
        [cfgItem setTag:4];
        [cfgItem setTarget:del];
        [menu addItem:cfgItem];
        [cfgItem release];
        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit HyperDeck" action:@selector(menuClicked:) keyEquivalent:@"q"];
        [quitItem setTag:5];
        [quitItem setTarget:del];
        [menu addItem:quitItem];
        [quitItem release];

        NSStatusBar *bar = [NSStatusBar systemStatusBar];
        NSStatusItem *barItem = [bar statusItemWithLength:NSVariableStatusItemLength];
        NSImage *img = pb_create_menubar_icon();
        if (!img) {
            img = [NSImage imageWithSystemSymbolName:@"iphone" accessibilityDescription:@"HyperDeck"];
            if (img) {
                [img setTemplate:YES];
            }
        }
        if (img) {
            [[barItem button] setImage:img];
        } else {
            [[barItem button] setTitle:@"HyperDeck"];
        }
        [barItem setMenu:menu];
        [menu release];

        int initConn = 0;
        int alreadyStopped = poll_fn ? poll_fn(&initConn, ctx) : 1;
        if (!alreadyStopped) {
            del.lastConn = initConn;
            [del.statusItem setTitle:(initConn ? @"Phone connected" : @"Waiting for a phone…")];

            NSTimer *timer = [NSTimer timerWithTimeInterval:1.0
                                                     target:del
                                                   selector:@selector(onPollTimer:)
                                                   userInfo:nil
                                                    repeats:YES];
            [timer setTolerance:0.25];
            [[NSRunLoop currentRunLoop] addTimer:timer forMode:NSRunLoopCommonModes];
            del.pollTimer = timer;

            pthread_mutex_lock(&g_menubar_lock);
            g_active_delegate = [del retain];
            pthread_mutex_unlock(&g_menubar_lock);

            [app run];

            pthread_mutex_lock(&g_menubar_lock);
            PBMenuDelegate *active = g_active_delegate;
            g_active_delegate = nil;
            pthread_mutex_unlock(&g_menubar_lock);
            [active release];
        }

        [del stopRunLoop];
        [bar removeStatusItem:barItem];
        [app setDelegate:nil];
        [del release];
    }
}

static void pb_copy_err(NSError *err, char *err_buf, size_t err_len) {
    if (!err_buf || err_len == 0) {
        return;
    }
    const char *msg = err ? [[err localizedDescription] UTF8String] : "unknown error";
    if (!msg) {
        msg = "unknown error";
    }
    strlcpy(err_buf, msg, err_len);
}

int pb_service_register_agent(const char *plist_name_utf8, char *err_buf, size_t err_len) {
    @autoreleasepool {
        if (!plist_name_utf8 || !*plist_name_utf8) {
            if (err_buf && err_len > 0) {
                strlcpy(err_buf, "missing plist name", err_len);
            }
            return -1;
        }
        if (@available(macOS 13.0, *)) {
            NSString *name = [NSString stringWithUTF8String:plist_name_utf8];
            SMAppService *svc = [SMAppService agentServiceWithPlistName:name];
            NSError *err = nil;
            if ([svc registerAndReturnError:&err]) {
                return 0;
            }
            pb_copy_err(err, err_buf, err_len);
            return -1;
        }
        if (err_buf && err_len > 0) {
            strlcpy(err_buf, "SMAppService requires macOS 13.0 or newer", err_len);
        }
        return -1;
    }
}

int pb_service_unregister_agent(const char *plist_name_utf8, char *err_buf, size_t err_len) {
    @autoreleasepool {
        if (!plist_name_utf8 || !*plist_name_utf8) {
            if (err_buf && err_len > 0) {
                strlcpy(err_buf, "missing plist name", err_len);
            }
            return -1;
        }
        if (@available(macOS 13.0, *)) {
            NSString *name = [NSString stringWithUTF8String:plist_name_utf8];
            SMAppService *svc = [SMAppService agentServiceWithPlistName:name];
            NSError *err = nil;
            if ([svc unregisterAndReturnError:&err]) {
                return 0;
            }
            pb_copy_err(err, err_buf, err_len);
            return -1;
        }
        if (err_buf && err_len > 0) {
            strlcpy(err_buf, "SMAppService requires macOS 13.0 or newer", err_len);
        }
        return -1;
    }
}

// SMAppService status for the bundled agent plist: 0 not registered, 1 enabled, 2 requires the
// user's approval in System Settings > Login Items, 3 not found; -1 when SMAppService is unavailable.
int pb_service_status(const char *plist_name_utf8) {
    @autoreleasepool {
        if (!plist_name_utf8 || !*plist_name_utf8) {
            return -1;
        }
        if (@available(macOS 13.0, *)) {
            NSString *name = [NSString stringWithUTF8String:plist_name_utf8];
            SMAppService *svc = [SMAppService agentServiceWithPlistName:name];
            return (int)svc.status;
        }
        return -1;
    }
}

void pb_service_open_login_items(void) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            [SMAppService openSystemSettingsLoginItems];
        }
    }
}
