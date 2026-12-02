#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#include <stdlib.h>
#include <string.h>

static char *pb_json_cstr(id obj) {
    if (!obj) {
        return NULL;
    }
    NSError *err = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:obj options:0 error:&err];
    if (!data || err) {
        return NULL;
    }
    NSString *str = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
    if (!str) {
        return NULL;
    }
    const char *utf8 = [str UTF8String];
    char *copy = utf8 ? strdup(utf8) : NULL;
    [str release];
    return copy;
}

void pb_dock_free_str(char *s) {
    free(s);
}

char *pb_dock_running_apps_json(void) {
    @autoreleasepool {
        NSMutableArray *out = [NSMutableArray array];
        NSString *selfBundle = [[NSBundle mainBundle] bundleIdentifier];
        pid_t selfPid = [[NSProcessInfo processInfo] processIdentifier];
        NSArray<NSRunningApplication *> *apps = [[NSWorkspace sharedWorkspace] runningApplications];
        for (NSRunningApplication *app in apps) {
            if (app.activationPolicy != NSApplicationActivationPolicyRegular) {
                continue;
            }
            if (app.processIdentifier == selfPid) {
                continue;
            }
            NSString *bid = app.bundleIdentifier ?: @"";
            if (selfBundle && [bid isEqualToString:selfBundle]) {
                continue;
            }
            if ([bid isEqualToString:@"com.prabhat.hyperdeck"] || [bid isEqualToString:@"com.prabhat.deskbox"]) {
                continue;
            }
            NSString *path = app.bundleURL ? app.bundleURL.path : @"";
            NSString *name = app.localizedName ?: @"";
            if (name.length == 0 && path.length > 0) {
                name = [[path lastPathComponent] stringByDeletingPathExtension];
            }
            if (name.length == 0 && bid.length == 0 && path.length == 0) {
                continue;
            }
            [out addObject:@{
                @"pid" : @(app.processIdentifier),
                @"name" : name,
                @"bundleId" : bid,
                @"path" : path,
                @"active" : (app.isActive ? @YES : @NO),
                @"hidden" : (app.isHidden ? @YES : @NO),
            }];
        }
        return pb_json_cstr(out);
    }
}

char *pb_dock_read_prefs_json(void) {
    @autoreleasepool {
        NSUserDefaults *defaults = [[[NSUserDefaults alloc] initWithSuiteName:@"com.apple.dock"] autorelease];
        BOOL autohide = [defaults boolForKey:@"autohide"];
        BOOL magnification = [defaults boolForKey:@"magnification"];
        NSString *edge = [defaults stringForKey:@"orientation"];
        if (edge.length == 0) {
            edge = @"bottom";
        }
        double tileSize = [defaults doubleForKey:@"tilesize"];
        if (tileSize <= 0.0) {
            tileSize = 64.0;
        }
        return pb_json_cstr(@{
            @"autohide" : (autohide ? @YES : @NO),
            @"magnification" : (magnification ? @YES : @NO),
            @"edge" : edge,
            @"tileSize" : @(tileSize),
        });
    }
}

char *pb_dock_read_plist_apps_json(const char *plist_path_utf8) {
    @autoreleasepool {
        if (!plist_path_utf8 || !*plist_path_utf8) {
            return strdup("[]");
        }
        NSString *plistPath = [NSString stringWithUTF8String:plist_path_utf8];
        NSData *data = [NSData dataWithContentsOfFile:plistPath];
        if (!data) {
            return strdup("[]");
        }
        NSError *err = nil;
        id plist = [NSPropertyListSerialization propertyListWithData:data
                                                             options:NSPropertyListImmutable
                                                              format:NULL
                                                               error:&err];
        if (![plist isKindOfClass:[NSDictionary class]]) {
            return strdup("[]");
        }
        NSArray *persistent = [(NSDictionary *)plist objectForKey:@"persistent-apps"];
        if (![persistent isKindOfClass:[NSArray class]]) {
            return strdup("[]");
        }
        NSMutableArray *out = [NSMutableArray array];
        NSWorkspace *ws = [NSWorkspace sharedWorkspace];
        for (id entry in persistent) {
            if (![entry isKindOfClass:[NSDictionary class]]) {
                continue;
            }
            NSDictionary *tile = [(NSDictionary *)entry objectForKey:@"tile-data"];
            if (![tile isKindOfClass:[NSDictionary class]]) {
                continue;
            }
            NSString *bid = [tile objectForKey:@"bundle-identifier"];
            if (![bid isKindOfClass:[NSString class]]) {
                bid = @"";
            }
            NSString *label = [tile objectForKey:@"file-label"];
            if (![label isKindOfClass:[NSString class]]) {
                label = @"";
            }
            NSString *path = @"";
            NSDictionary *fileData = [tile objectForKey:@"file-data"];
            if ([fileData isKindOfClass:[NSDictionary class]]) {
                NSString *urlStr = [fileData objectForKey:@"_CFURLString"];
                if ([urlStr isKindOfClass:[NSString class]] && urlStr.length > 0) {
                    NSURL *u = [NSURL URLWithString:urlStr];
                    if (u && u.isFileURL) {
                        path = u.path ?: @"";
                    } else if ([urlStr hasPrefix:@"/"]) {
                        path = urlStr;
                    }
                }
            }
            if ((path.length == 0 || ![[NSFileManager defaultManager] fileExistsAtPath:path]) && bid.length > 0) {
                NSURL *resolved = [ws URLForApplicationWithBundleIdentifier:bid];
                if (resolved && resolved.isFileURL && resolved.path.length > 0) {
                    path = resolved.path;
                }
            }
            if (path.length > 1 && [path hasSuffix:@"/"]) {
                path = [path substringToIndex:path.length - 1];
            }
            if (label.length == 0 && path.length > 0) {
                label = [[path lastPathComponent] stringByDeletingPathExtension];
            }
            if (label.length == 0 && bid.length == 0 && path.length == 0) {
                continue;
            }
            [out addObject:@{
                @"name" : label,
                @"bundleId" : bid,
                @"path" : path,
            }];
        }
        return pb_json_cstr(out) ?: strdup("[]");
    }
}

int pb_dock_app_action(int pid, const char *action_utf8) {
    @autoreleasepool {
        if (pid <= 0 || !action_utf8) {
            return 0;
        }
        NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (!app || app.terminated) {
            return 0;
        }
        NSString *act = [NSString stringWithUTF8String:action_utf8];
        if ([act isEqualToString:@"focus"]) {
            if (app.isHidden) {
                [app unhide];
            }
            return [app activateWithOptions:NSApplicationActivateAllWindows] ? 1 : 0;
        }
        if ([act isEqualToString:@"hide"]) {
            return [app hide] ? 1 : 0;
        }
        if ([act isEqualToString:@"unhide"]) {
            return [app unhide] ? 1 : 0;
        }
        if ([act isEqualToString:@"quit"]) {
            return [app terminate] ? 1 : 0;
        }
        return 0;
    }
}
