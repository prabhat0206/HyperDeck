#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ServiceManagement/ServiceManagement.h>
#include <pthread.h>
#include <string.h>

typedef void (*pb_menubar_cb_t)(int tag, void *ctx);
typedef int (*pb_menubar_poll_t)(int *out_connected, void *ctx);

@interface PBMenuDelegate : NSObject <NSApplicationDelegate>
@property (nonatomic, assign) pb_menubar_cb_t callback;
@property (nonatomic, assign) void *ctx;
@property (nonatomic, strong) NSMenu *menu;
@property (nonatomic, assign) int quitRequested;
- (void)menuClicked:(id)sender;
- (void)closeMenu:(id)sender;
@end

@implementation PBMenuDelegate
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
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    self.quitRequested = 1;
    if (self.callback) {
        self.callback(5, self.ctx);
    }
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
        del.ctx = ctx;
        [app setDelegate:del];

        NSMenu *menu = [[NSMenu alloc] init];
        [menu setAutoenablesItems:NO];
        del.menu = menu;

        NSString *verTitle = version_utf8
            ? [NSString stringWithFormat:@"DeskBox %s", version_utf8]
            : @"DeskBox";
        NSMenuItem *hdrItem = [[NSMenuItem alloc] initWithTitle:verTitle action:nil keyEquivalent:@""];
        [hdrItem setEnabled:NO];
        [menu addItem:hdrItem];

        NSMenuItem *statusItem = [[NSMenuItem alloc] initWithTitle:@"Waiting for a phone…" action:nil keyEquivalent:@""];
        [statusItem setEnabled:NO];
        [menu addItem:statusItem];
        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *openItem = [[NSMenuItem alloc] initWithTitle:@"Open Settings" action:@selector(menuClicked:) keyEquivalent:@","];
        [openItem setTag:1];
        [openItem setTarget:del];
        [menu addItem:openItem];

        NSMenuItem *restartItem = [[NSMenuItem alloc] initWithTitle:@"Restart Agent" action:@selector(menuClicked:) keyEquivalent:@""];
        [restartItem setTag:2];
        [restartItem setTarget:del];
        [menu addItem:restartItem];
        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *logItem = [[NSMenuItem alloc] initWithTitle:@"Show Log" action:@selector(menuClicked:) keyEquivalent:@""];
        [logItem setTag:3];
        [logItem setTarget:del];
        [menu addItem:logItem];

        NSMenuItem *cfgItem = [[NSMenuItem alloc] initWithTitle:@"Open Config Folder" action:@selector(menuClicked:) keyEquivalent:@""];
        [cfgItem setTag:4];
        [cfgItem setTarget:del];
        [menu addItem:cfgItem];
        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit DeskBox" action:@selector(menuClicked:) keyEquivalent:@"q"];
        [quitItem setTag:5];
        [quitItem setTarget:del];
        [menu addItem:quitItem];

        NSStatusBar *bar = [NSStatusBar systemStatusBar];
        NSStatusItem *barItem = [bar statusItemWithLength:NSVariableStatusItemLength];
        NSImage *img = [NSImage imageWithSystemSymbolName:@"iphone" accessibilityDescription:@"DeskBox"];
        if (img) {
            [img setTemplate:YES];
            [[barItem button] setImage:img];
        } else {
            [[barItem button] setTitle:@"DeskBox"];
        }
        [barItem setMenu:menu];

        [app finishLaunching];

        int lastConn = -1;
        for (int tick = 0;; tick++) {
            @autoreleasepool {
                int connected = 0;
                int should_stop = poll_fn ? poll_fn(&connected, ctx) : 1;
                if (should_stop) {
                    [menu cancelTracking];
                    break;
                }
                if (tick % 2 == 0 && connected != lastConn) {
                    lastConn = connected;
                    [statusItem setTitle:(connected ? @"Phone connected" : @"Waiting for a phone…")];
                }
                NSDate *until = [NSDate dateWithTimeIntervalSinceNow:0.5];
                NSEvent *ev = [app nextEventMatchingMask:NSEventMaskAny
                                               untilDate:until
                                                  inMode:NSDefaultRunLoopMode
                                                 dequeue:YES];
                if (ev) {
                    [app sendEvent:ev];
                }
            }
        }
        [bar removeStatusItem:barItem];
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
