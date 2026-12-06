#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#include <stdlib.h>
#include <string.h>

// The Mac's desktop picture, for the phone panel's "Mac desktop" background.

// The file the main screen's desktop picture comes from, or NULL (no screen, or a folder/rotation without one file).
// Free with pb_wallpaper_free.
char *pb_wallpaper_path(void) {
    @autoreleasepool {
        NSScreen *screen = [NSScreen mainScreen];
        if (!screen) {
            NSArray<NSScreen *> *all = [NSScreen screens];
            screen = all.count ? all[0] : nil;
        }
        if (!screen) {
            return NULL;
        }
        NSURL *url = [[NSWorkspace sharedWorkspace] desktopImageURLForScreen:screen];
        if (!url || !url.isFileURL) {
            return NULL;
        }
        NSNumber *isDir = nil;
        if ([url getResourceValue:&isDir forKey:NSURLIsDirectoryKey error:nil] && isDir.boolValue) {
            return NULL;
        }
        const char *p = url.fileSystemRepresentation;
        return p ? strdup(p) : NULL;
    }
}

// A .madesktop file (the system's dynamic and aerial wallpapers) is a small plist naming an asset, not a picture:
// the downloaded asset's picture when there is one, else its thumbnail.
static NSString *pb_wallpaper_resolve(NSString *path) {
    if (![path.pathExtension.lowercaseString isEqualToString:@"madesktop"]) {
        return path;
    }
    NSDictionary *pl = [NSDictionary dictionaryWithContentsOfFile:path];
    NSString *asset = [pl[@"mobileAssetID"] isKindOfClass:[NSString class]] ? pl[@"mobileAssetID"] : nil;
    if (asset.length) {
        NSString *root = @"/System/Library/AssetsV2/com_apple_MobileAsset_DesktopPicture";
        NSDirectoryEnumerator *en = [[NSFileManager defaultManager] enumeratorAtPath:root];
        NSString *best = nil;
        unsigned long long bestSize = 0;
        for (NSString *rel in en) {
            if (en.level > 4) { [en skipDescendants]; continue; }
            NSString *ext = rel.pathExtension.lowercaseString;
            if (!([ext isEqualToString:@"heic"] || [ext isEqualToString:@"jpg"] || [ext isEqualToString:@"png"])) continue;
            if ([rel rangeOfString:asset options:NSCaseInsensitiveSearch].location == NSNotFound) continue;
            unsigned long long size = en.fileAttributes.fileSize;
            if (size > bestSize) { bestSize = size; best = [root stringByAppendingPathComponent:rel]; }
        }
        if (best) return best;
    }
    NSString *thumb = [pl[@"thumbnailPath"] isKindOfClass:[NSString class]] ? pl[@"thumbnailPath"] : nil;
    return thumb.length ? thumb : path;
}

// The picture at `path` scaled so its longer side is at most `max_px`, as JPEG. NULL when it can't be read
// (a dynamic or aerial wallpaper ImageIO can't decode, a missing file). Free with pb_wallpaper_free.
unsigned char *pb_wallpaper_jpeg(const char *path, int max_px, size_t *out_len) {
    *out_len = 0;
    if (!path) {
        return NULL;
    }
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithPath:pb_wallpaper_resolve([NSString stringWithUTF8String:path])];
        CGImageSourceRef src = CGImageSourceCreateWithURL((CFURLRef)url, NULL);
        if (!src) {
            return NULL;
        }
        NSDictionary *thumbOpts = @{
            (id)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
            (id)kCGImageSourceCreateThumbnailWithTransform: @YES,
            (id)kCGImageSourceThumbnailMaxPixelSize: @(max_px),
        };
        CGImageRef img = CGImageSourceCreateThumbnailAtIndex(src, 0, (CFDictionaryRef)thumbOpts);
        CFRelease(src);
        if (!img) {
            return NULL;
        }
        NSMutableData *data = [NSMutableData data];
        CGImageDestinationRef dst = CGImageDestinationCreateWithData((CFMutableDataRef)data, CFSTR("public.jpeg"), 1, NULL);
        if (!dst) {
            CGImageRelease(img);
            return NULL;
        }
        NSDictionary *props = @{ (id)kCGImageDestinationLossyCompressionQuality: @0.82 };
        CGImageDestinationAddImage(dst, img, (CFDictionaryRef)props);
        BOOL ok = CGImageDestinationFinalize(dst);
        CFRelease(dst);
        CGImageRelease(img);
        if (!ok || data.length == 0) {
            return NULL;
        }
        unsigned char *buf = malloc(data.length);
        if (!buf) {
            return NULL;
        }
        memcpy(buf, data.bytes, data.length);
        *out_len = data.length;
        return buf;
    }
}

void pb_wallpaper_free(void *p) {
    free(p);
}
