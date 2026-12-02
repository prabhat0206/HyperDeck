#import <AppKit/AppKit.h>
#import <CoreFoundation/CoreFoundation.h>
#import <Foundation/Foundation.h>
#include <stdlib.h>
#include <string.h>

static char *pb_theme_json_cstr(id obj) {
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

void pb_theme_free_str(char *s) {
    free(s);
}

char *pb_theme_read_json(void) {
    @autoreleasepool {
        CFPreferencesAppSynchronize(kCFPreferencesAnyApplication);
        CFPreferencesAppSynchronize(CFSTR("com.apple.universalaccess"));

        BOOL isDark = NO;
        CFPropertyListRef styleRef = CFPreferencesCopyValue(
            CFSTR("AppleInterfaceStyle"),
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost
        );
        if (styleRef) {
            if (CFGetTypeID(styleRef) == CFStringGetTypeID()) {
                NSString *styleStr = (NSString *)styleRef;
                isDark = ([styleStr caseInsensitiveCompare:@"Dark"] == NSOrderedSame);
            }
            CFRelease(styleRef);
        }

        BOOL hasAccentIndex = NO;
        int accentIndex = 4;
        CFPropertyListRef accentRef = CFPreferencesCopyValue(
            CFSTR("AppleAccentColor"),
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost
        );
        if (accentRef) {
            if (CFGetTypeID(accentRef) == CFNumberGetTypeID()) {
                accentIndex = [(NSNumber *)accentRef intValue];
                hasAccentIndex = YES;
            }
            CFRelease(accentRef);
        }

        BOOL reduceValid = NO;
        Boolean prefReduce = CFPreferencesGetAppBooleanValue(
            CFSTR("reduceTransparency"),
            CFSTR("com.apple.universalaccess"),
            (Boolean *)&reduceValid
        );
        BOOL wsReduce = [[NSWorkspace sharedWorkspace] accessibilityDisplayShouldReduceTransparency];
        BOOL reduceTransparency = (reduceValid && prefReduce) || wsReduce;

        __block NSString *accentHex = nil;
        NSAppearanceName targetAppName = isDark ? NSAppearanceNameDarkAqua : NSAppearanceNameAqua;
        NSAppearance *targetApp = [NSAppearance appearanceNamed:targetAppName];
        void (^sampleColor)(void) = ^{
            NSColor *ctrl = [[NSColor controlAccentColor] colorUsingColorSpace:[NSColorSpace sRGBColorSpace]];
            if (ctrl) {
                int r = (int)llround(fmax(0.0, fmin(1.0, [ctrl redComponent])) * 255.0);
                int g = (int)llround(fmax(0.0, fmin(1.0, [ctrl greenComponent])) * 255.0);
                int b = (int)llround(fmax(0.0, fmin(1.0, [ctrl blueComponent])) * 255.0);
                accentHex = [[NSString stringWithFormat:@"#%02x%02x%02x", r, g, b] retain];
            }
        };
        if (@available(macOS 11.0, *)) {
            if (targetApp) {
                [targetApp performAsCurrentDrawingAppearance:sampleColor];
            } else {
                sampleColor();
            }
        } else {
            sampleColor();
        }
        NSString *safeHex = accentHex ? [accentHex autorelease] : @"";

        return pb_theme_json_cstr(@{
            @"appearance" : (isDark ? @"dark" : @"light"),
            @"hasAccentIndex" : (hasAccentIndex ? @YES : @NO),
            @"accentIndex" : @(accentIndex),
            @"accentHex" : safeHex,
            @"reduceTransparency" : (reduceTransparency ? @YES : @NO),
        });
    }
}
