#import <AppKit/AppKit.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <math.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define PB_RING_CAP (1u << 17)
#define PB_RING_MASK (PB_RING_CAP - 1u)

typedef OSStatus (*pb_create_tap_fn)(CATapDescription *, AudioObjectID *);
typedef OSStatus (*pb_destroy_tap_fn)(AudioObjectID);
typedef int (*pb_tcc_preflight_fn)(CFStringRef, CFDictionaryRef);

typedef struct {
    atomic_bool alive;
    void *bridge;
} PBAudioTapListenerCtx;

typedef struct {
    float samples[PB_RING_CAP];
    atomic_uint_fast64_t write_idx;
    atomic_uint_fast64_t read_idx;
    atomic_uint_fast64_t callback_count;
    atomic_uint_fast64_t nonzero_callbacks;
    atomic_uint_fast32_t sample_rate_hz;
    atomic_uint_fast32_t skip_input_channels;
    atomic_bool io_active;
} PBAudioTapRing;

static char *pb_tap_json_cstr(id obj) {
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

static BOOL pb_tap_api_available(pb_create_tap_fn *outCreate, pb_destroy_tap_fn *outDestroy) {
    if (@available(macOS 14.2, *)) {
        Class cls = NSClassFromString(@"CATapDescription");
        pb_create_tap_fn createFn = (pb_create_tap_fn)dlsym(RTLD_DEFAULT, "AudioHardwareCreateProcessTap");
        pb_destroy_tap_fn destroyFn = (pb_destroy_tap_fn)dlsym(RTLD_DEFAULT, "AudioHardwareDestroyProcessTap");
        if (cls && createFn && destroyFn) {
            if (outCreate) *outCreate = createFn;
            if (outDestroy) *outDestroy = destroyFn;
            return YES;
        }
    }
    if (outCreate) *outCreate = NULL;
    if (outDestroy) *outDestroy = NULL;
    return NO;
}

static NSString *pb_tcc_permission_string(void) {
    static pb_tcc_preflight_fn preflight = NULL;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        void *h = dlopen("/System/Library/PrivateFrameworks/TCC.framework/TCC", RTLD_LAZY);
        if (h) {
            preflight = (pb_tcc_preflight_fn)dlsym(h, "TCCAccessPreflight");
        }
    });
    if (!preflight) {
        return @"unknown";
    }
    int r = preflight(CFSTR("kTCCServiceAudioCapture"), NULL);
    switch (r) {
        case 0: return @"allowed";
        case 1: return @"denied";
        case 2: return @"notDetermined";
        default: return @"unknown";
    }
}

static AudioObjectID pb_default_output_device(void) {
    AudioObjectID dev = kAudioObjectUnknown;
    UInt32 sz = sizeof(dev);
    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, &sz, &dev) != noErr) {
        return kAudioObjectUnknown;
    }
    return dev;
}

static NSString *pb_audio_obj_string(AudioObjectID obj, AudioObjectPropertySelector sel) {
    if (obj == kAudioObjectUnknown) {
        return nil;
    }
    CFStringRef cf = NULL;
    UInt32 sz = sizeof(CFStringRef);
    AudioObjectPropertyAddress addr = {
        sel,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(obj, &addr, 0, NULL, &sz, &cf) != noErr || !cf) {
        return nil;
    }
    NSString *out = [NSString stringWithString:(NSString *)cf];
    CFRelease(cf);
    return out;
}

static UInt32 pb_device_input_channels(AudioObjectID dev) {
    if (dev == kAudioObjectUnknown) {
        return 0;
    }
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyStreamConfiguration,
        kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyElementMain
    };
    UInt32 sz = 0;
    if (AudioObjectGetPropertyDataSize(dev, &addr, 0, NULL, &sz) != noErr || sz == 0) {
        return 0;
    }
    AudioBufferList *abl = (AudioBufferList *)malloc(sz);
    if (!abl) {
        return 0;
    }
    UInt32 channels = 0;
    if (AudioObjectGetPropertyData(dev, &addr, 0, NULL, &sz, abl) == noErr) {
        for (UInt32 i = 0; i < abl->mNumberBuffers; i++) {
            channels += abl->mBuffers[i].mNumberChannels;
        }
    }
    free(abl);
    return channels;
}

static Float64 pb_device_nominal_rate(AudioObjectID dev) {
    if (dev == kAudioObjectUnknown) {
        return 0.0;
    }
    Float64 rate = 0.0;
    UInt32 sz = sizeof(rate);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(dev, &addr, 0, NULL, &sz, &rate) == noErr && rate > 0.0) {
        return rate;
    }
    return 0.0;
}

static UInt32 pb_device_output_latency_frames(AudioObjectID dev) {
    if (dev == kAudioObjectUnknown) {
        return 0;
    }
    UInt32 devLat = 0, safety = 0, streamLat = 0;
    UInt32 sz = sizeof(UInt32);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyLatency,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    AudioObjectGetPropertyData(dev, &addr, 0, NULL, &sz, &devLat);
    addr.mSelector = kAudioDevicePropertySafetyOffset;
    sz = sizeof(UInt32);
    AudioObjectGetPropertyData(dev, &addr, 0, NULL, &sz, &safety);

    addr.mSelector = kAudioDevicePropertyStreams;
    UInt32 streamSz = 0;
    if (AudioObjectGetPropertyDataSize(dev, &addr, 0, NULL, &streamSz) == noErr && streamSz >= sizeof(AudioStreamID)) {
        AudioStreamID *streams = (AudioStreamID *)malloc(streamSz);
        if (streams) {
            if (AudioObjectGetPropertyData(dev, &addr, 0, NULL, &streamSz, streams) == noErr && streamSz >= sizeof(AudioStreamID)) {
                AudioObjectPropertyAddress sa = {
                    kAudioStreamPropertyLatency,
                    kAudioObjectPropertyScopeGlobal,
                    kAudioObjectPropertyElementMain
                };
                UInt32 lsz = sizeof(UInt32);
                AudioObjectGetPropertyData(streams[0], &sa, 0, NULL, &lsz, &streamLat);
            }
            free(streams);
        }
    }
    return devLat + safety + streamLat;
}

static NSString *pb_transport_string(AudioObjectID dev) {
    if (dev == kAudioObjectUnknown) {
        return @"other";
    }
    UInt32 tr = 0;
    UInt32 sz = sizeof(tr);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyTransportType,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(dev, &addr, 0, NULL, &sz, &tr) != noErr) {
        return @"other";
    }
    switch (tr) {
        case kAudioDeviceTransportTypeBluetooth: return @"bluetooth";
        case kAudioDeviceTransportTypeBluetoothLE: return @"bluetoothLe";
        case kAudioDeviceTransportTypeAirPlay: return @"airplay";
        case kAudioDeviceTransportTypeUSB: return @"usb";
        case kAudioDeviceTransportTypeBuiltIn: return @"builtIn";
        default: return @"other";
    }
}

static AudioObjectID pb_translate_pid_to_process_object(pid_t pid) {
    AudioObjectID obj = kAudioObjectUnknown;
    UInt32 sz = sizeof(obj);
    pid_t q = pid;
    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyTranslatePIDToProcessObject,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, sizeof(q), &q, &sz, &obj) != noErr) {
        return kAudioObjectUnknown;
    }
    return obj;
}

static NSArray<NSDictionary *> *pb_list_audio_apps(NSArray<NSNumber *> **outMatchedObjs, NSString *filterBundle) {
    NSMutableArray<NSDictionary *> *apps = [NSMutableArray array];
    NSMutableArray<NSNumber *> *matched = [NSMutableArray array];
    NSMutableDictionary<NSString *, NSNumber *> *seenIdx = [NSMutableDictionary dictionary];

    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyProcessObjectList,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    UInt32 sz = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &addr, 0, NULL, &sz) != noErr || sz == 0) {
        if (outMatchedObjs) *outMatchedObjs = matched;
        return apps;
    }
    UInt32 count = sz / sizeof(AudioObjectID);
    AudioObjectID *objs = (AudioObjectID *)malloc(sz);
    if (!objs) {
        if (outMatchedObjs) *outMatchedObjs = matched;
        return apps;
    }
    pid_t selfPid = getpid();
    NSString *filterTrim = filterBundle ? [[filterBundle stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]] lowercaseString] : @"";

    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, &sz, objs) == noErr) {
        for (UInt32 i = 0; i < count; i++) {
            AudioObjectID procObj = objs[i];
            pid_t pid = 0;
            UInt32 psz = sizeof(pid);
            AudioObjectPropertyAddress pa = {
                kAudioProcessPropertyPID,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            AudioObjectGetPropertyData(procObj, &pa, 0, NULL, &psz, &pid);
            if (pid == selfPid || pid <= 0) {
                continue;
            }

            CFStringRef cfBid = NULL;
            UInt32 bsz = sizeof(CFStringRef);
            pa.mSelector = kAudioProcessPropertyBundleID;
            AudioObjectGetPropertyData(procObj, &pa, 0, NULL, &bsz, &cfBid);
            NSString *bundleId = cfBid ? [NSString stringWithString:(NSString *)cfBid] : @"";
            if (cfBid) {
                CFRelease(cfBid);
            }
            if ([bundleId length] == 0) {
                continue;
            }

            UInt32 runningOut = 0;
            UInt32 rsz = sizeof(runningOut);
            pa.mSelector = kAudioProcessPropertyIsRunningOutput;
            AudioObjectGetPropertyData(procObj, &pa, 0, NULL, &rsz, &runningOut);

            if ([filterTrim length] > 0 && [[bundleId lowercaseString] isEqualToString:filterTrim]) {
                [matched addObject:@(procObj)];
            }

            NSNumber *existingIdx = seenIdx[bundleId];
            if (existingIdx) {
                if (runningOut) {
                    NSUInteger idx = [existingIdx unsignedIntegerValue];
                    NSMutableDictionary *entry = [[apps[idx] mutableCopy] autorelease];
                    entry[@"runningOutput"] = @YES;
                    apps[idx] = entry;
                }
            } else {
                NSString *appName = nil;
                NSRunningApplication *ra = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
                if (ra && [ra.localizedName length] > 0) {
                    appName = ra.localizedName;
                } else {
                    NSURL *appUrl = [[NSWorkspace sharedWorkspace] URLForApplicationWithBundleIdentifier:bundleId];
                    if (appUrl && appUrl.path.length > 0) {
                        appName = [[appUrl.path lastPathComponent] stringByDeletingPathExtension];
                    }
                }
                if (!appName || [appName length] == 0) {
                    appName = bundleId;
                }
                seenIdx[bundleId] = @([apps count]);
                [apps addObject:@{
                    @"name" : appName,
                    @"bundleId" : bundleId,
                    @"pid" : @(pid),
                    @"runningOutput" : runningOut ? @YES : @NO,
                }];
            }
        }
    }
    free(objs);
    [apps sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
        BOOL ra = [a[@"runningOutput"] boolValue];
        BOOL rb = [b[@"runningOutput"] boolValue];
        if (ra != rb) {
            return ra ? NSOrderedAscending : NSOrderedDescending;
        }
        return [a[@"bundleId"] caseInsensitiveCompare:b[@"bundleId"]];
    }];
    if (outMatchedObjs) {
        *outMatchedObjs = matched;
    }
    return apps;
}

static inline void pb_ring_push(PBAudioTapRing *ring, float sample) {
    uint64_t w = atomic_load_explicit(&ring->write_idx, memory_order_relaxed);
    uint64_t r = atomic_load_explicit(&ring->read_idx, memory_order_acquire);
    if ((w - r) >= PB_RING_CAP) {
        atomic_store_explicit(&ring->read_idx, w - PB_RING_CAP + 1, memory_order_release);
    }
    ring->samples[w & PB_RING_MASK] = sample;
    atomic_store_explicit(&ring->write_idx, w + 1, memory_order_release);
}

@interface PBAudioTapBridge : NSObject {
    dispatch_queue_t _ctrlQueue;
    dispatch_queue_t _ioQueue;
    PBAudioTapRing *_ring;

    BOOL _running;
    AudioObjectID _tapID;
    AudioObjectID _aggregateID;
    AudioDeviceIOProcID _ioProcID;
    AudioObjectID _watchedOutputDev;
    NSString *_activeOutputUID;
    Float64 _activeSampleRate;
    NSString *_appFilter;
    NSString *_lastError;
    uint64_t _rebuildGen;
    PBAudioTapListenerCtx *_defaultOutCtx;
    PBAudioTapListenerCtx *_rateCtx;
}
+ (instancetype)shared;
- (NSDictionary *)statusDict;
- (NSDictionary *)startWithFilter:(NSString *)appFilter;
- (NSDictionary *)stop;
- (size_t)drainSamples:(float *)out maxSamples:(size_t)maxSamples outRateHz:(uint32_t *)outRateHz;
- (void)scheduleRebuild:(NSString *)why onlyIfChanged:(BOOL)onlyIfChanged;
@end

static OSStatus pb_default_output_listener(
    AudioObjectID obj,
    UInt32 numAddresses,
    const AudioObjectPropertyAddress *addresses,
    void *clientData
) {
    (void)obj; (void)numAddresses; (void)addresses;
    PBAudioTapListenerCtx *ctx = (PBAudioTapListenerCtx *)clientData;
    if (!ctx || !atomic_load_explicit(&ctx->alive, memory_order_acquire)) {
        return noErr;
    }
    PBAudioTapBridge *bridge = (PBAudioTapBridge *)ctx->bridge;
    if (bridge) {
        [bridge scheduleRebuild:@"defaultOutputChanged" onlyIfChanged:YES];
    }
    return noErr;
}

static OSStatus pb_sample_rate_listener(
    AudioObjectID obj,
    UInt32 numAddresses,
    const AudioObjectPropertyAddress *addresses,
    void *clientData
) {
    (void)obj; (void)numAddresses; (void)addresses;
    PBAudioTapListenerCtx *ctx = (PBAudioTapListenerCtx *)clientData;
    if (!ctx || !atomic_load_explicit(&ctx->alive, memory_order_acquire)) {
        return noErr;
    }
    PBAudioTapBridge *bridge = (PBAudioTapBridge *)ctx->bridge;
    if (bridge) {
        [bridge scheduleRebuild:@"nominalRateChanged" onlyIfChanged:YES];
    }
    return noErr;
}

static PBAudioTapBridge *g_audio_tap_bridge = nil;

@implementation PBAudioTapBridge

+ (instancetype)shared {
    @synchronized(self) {
        if (!g_audio_tap_bridge) {
            g_audio_tap_bridge = [[PBAudioTapBridge alloc] init];
        }
        return g_audio_tap_bridge;
    }
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _ctrlQueue = dispatch_queue_create("com.prabhat.hyperdeck.audiotap.ctrl", DISPATCH_QUEUE_SERIAL);
        dispatch_queue_attr_t ioAttr = dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
        _ioQueue = dispatch_queue_create("com.prabhat.hyperdeck.audiotap.io", ioAttr);
        _tapID = kAudioObjectUnknown;
        _aggregateID = kAudioObjectUnknown;
        _watchedOutputDev = kAudioObjectUnknown;
        _appFilter = [@"" copy];
        _ring = (PBAudioTapRing *)calloc(1, sizeof(PBAudioTapRing));
        atomic_init(&_ring->write_idx, 0);
        atomic_init(&_ring->read_idx, 0);
        atomic_init(&_ring->callback_count, 0);
        atomic_init(&_ring->nonzero_callbacks, 0);
        atomic_init(&_ring->sample_rate_hz, 48000);
        atomic_init(&_ring->skip_input_channels, 0);
        atomic_init(&_ring->io_active, false);
    }
    return self;
}

- (void)removeListenersLocked {
    if (_defaultOutCtx) {
        atomic_store_explicit(&_defaultOutCtx->alive, false, memory_order_release);
        AudioObjectPropertyAddress addr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &addr, pb_default_output_listener, _defaultOutCtx);
        _defaultOutCtx = NULL;
    }
    if (_rateCtx) {
        atomic_store_explicit(&_rateCtx->alive, false, memory_order_release);
        if (_aggregateID != kAudioObjectUnknown) {
            AudioObjectPropertyAddress addr = {
                kAudioDevicePropertyNominalSampleRate,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            AudioObjectRemovePropertyListener(_aggregateID, &addr, pb_sample_rate_listener, _rateCtx);
        }
        _rateCtx = NULL;
    }
    _watchedOutputDev = kAudioObjectUnknown;
}

- (void)teardownLocked {
    if (_ring) {
        atomic_store_explicit(&_ring->io_active, false, memory_order_release);
    }
    [self removeListenersLocked];

    if (_aggregateID != kAudioObjectUnknown && _ioProcID != NULL) {
        AudioDeviceStop(_aggregateID, _ioProcID);
        AudioDeviceDestroyIOProcID(_aggregateID, _ioProcID);
        _ioProcID = NULL;
    }
    if (_aggregateID != kAudioObjectUnknown) {
        AudioHardwareDestroyAggregateDevice(_aggregateID);
        _aggregateID = kAudioObjectUnknown;
    }
    if (_tapID != kAudioObjectUnknown) {
        pb_destroy_tap_fn destroyFn = NULL;
        if (pb_tap_api_available(NULL, &destroyFn) && destroyFn) {
            destroyFn(_tapID);
        }
        _tapID = kAudioObjectUnknown;
    }
    _running = NO;
    [_activeOutputUID release];
    _activeOutputUID = nil;
    _activeSampleRate = 0.0;
}

- (BOOL)startCaptureLocked:(NSString *)filter errorOut:(NSString **)errorOut {
    [self teardownLocked];

    pb_create_tap_fn createFn = NULL;
    pb_destroy_tap_fn destroyFn = NULL;
    if (!pb_tap_api_available(&createFn, &destroyFn) || !createFn || !destroyFn) {
        if (errorOut) *errorOut = @"macOS 14.2 or later is required for Core Audio Process Taps";
        return NO;
    }

    AudioObjectID outDev = pb_default_output_device();
    NSString *outUID = pb_audio_obj_string(outDev, kAudioDevicePropertyDeviceUID);
    if (!outUID || [outUID length] == 0) {
        if (errorOut) *errorOut = @"No active macOS audio output device found";
        return NO;
    }

    NSString *trimmedFilter = filter ? [filter stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]] : @"";
    [_appFilter release];
    _appFilter = [trimmedFilter copy];

    CATapDescription *tapDesc = nil;
    if ([trimmedFilter length] > 0) {
        NSArray<NSNumber *> *matched = nil;
        pb_list_audio_apps(&matched, trimmedFilter);
        if ([matched count] == 0) {
            if (errorOut) *errorOut = [NSString stringWithFormat:@"Selected app '%@' is not currently playing audio", trimmedFilter];
            return NO;
        }
        tapDesc = [[NSClassFromString(@"CATapDescription") alloc] initStereoMixdownOfProcesses:matched];
    } else {
        AudioObjectID selfObj = pb_translate_pid_to_process_object(getpid());
        NSArray<NSNumber *> *excl = (selfObj != kAudioObjectUnknown) ? @[@(selfObj)] : @[];
        tapDesc = [[NSClassFromString(@"CATapDescription") alloc] initStereoGlobalTapButExcludeProcesses:excl];
    }
    if (!tapDesc) {
        if (errorOut) *errorOut = @"Failed to create CATapDescription";
        return NO;
    }

    NSUUID *tapUuid = [NSUUID UUID];
    tapDesc.name = @"HyperDeck System Audio Tap";
    tapDesc.UUID = tapUuid;
    tapDesc.privateTap = YES;
    tapDesc.muteBehavior = CATapUnmuted;

    AudioObjectID tapID = kAudioObjectUnknown;
    OSStatus st = createFn(tapDesc, &tapID);
    NSString *tapUidStr = [[tapDesc.UUID UUIDString] copy];
    [tapDesc release];

    if (st != noErr || tapID == kAudioObjectUnknown) {
        [tapUidStr release];
        if (errorOut) *errorOut = [NSString stringWithFormat:@"AudioHardwareCreateProcessTap failed (OSStatus %d)", (int)st];
        return NO;
    }

    UInt32 subInCh = pb_device_input_channels(outDev);
    NSDictionary *aggDesc = @{
        @kAudioAggregateDeviceNameKey : @"HyperDeck Audio Tap",
        @kAudioAggregateDeviceUIDKey : [NSString stringWithFormat:@"com.prabhat.hyperdeck.tap.%@", [[NSUUID UUID] UUIDString]],
        @kAudioAggregateDeviceMainSubDeviceKey : outUID,
        @kAudioAggregateDeviceIsPrivateKey : @YES,
        @kAudioAggregateDeviceIsStackedKey : @NO,
        @kAudioAggregateDeviceTapAutoStartKey : @NO,
        @kAudioAggregateDeviceSubDeviceListKey : @[ @{ @kAudioSubDeviceUIDKey : outUID } ],
        @kAudioAggregateDeviceTapListKey : @[ @{
            @kAudioSubTapUIDKey : tapUidStr,
            @kAudioSubTapDriftCompensationKey : @YES,
        } ],
    };
    [tapUidStr release];

    AudioObjectID aggID = kAudioObjectUnknown;
    st = AudioHardwareCreateAggregateDevice((CFDictionaryRef)aggDesc, &aggID);
    if (st != noErr || aggID == kAudioObjectUnknown) {
        destroyFn(tapID);
        if (errorOut) *errorOut = [NSString stringWithFormat:@"AudioHardwareCreateAggregateDevice failed (OSStatus %d)", (int)st];
        return NO;
    }

    Float64 rate = pb_device_nominal_rate(aggID);
    if (rate <= 0.0) {
        rate = pb_device_nominal_rate(outDev);
    }
    if (rate <= 0.0) {
        rate = 48000.0;
    }

    if (!_ring) {
        destroyFn(tapID);
        AudioHardwareDestroyAggregateDevice(aggID);
        if (errorOut) *errorOut = @"Audio ring allocation failed";
        return NO;
    }

    atomic_store_explicit(&_ring->write_idx, 0, memory_order_relaxed);
    atomic_store_explicit(&_ring->read_idx, 0, memory_order_relaxed);
    atomic_store_explicit(&_ring->callback_count, 0, memory_order_relaxed);
    atomic_store_explicit(&_ring->nonzero_callbacks, 0, memory_order_relaxed);
    atomic_store_explicit(&_ring->sample_rate_hz, (uint32_t)llround(rate), memory_order_release);
    atomic_store_explicit(&_ring->skip_input_channels, subInCh, memory_order_release);
    atomic_store_explicit(&_ring->io_active, true, memory_order_release);

    PBAudioTapRing *ringPtr = _ring;
    AudioDeviceIOProcID ioProc = NULL;
    st = AudioDeviceCreateIOProcIDWithBlock(&ioProc, aggID, _ioQueue, ^(
        const AudioTimeStamp *inNow,
        const AudioBufferList *inInputData,
        const AudioTimeStamp *inInputTime,
        AudioBufferList *outOutputData,
        const AudioTimeStamp *inOutputTime
    ) {
        (void)inNow; (void)inInputTime; (void)outOutputData; (void)inOutputTime;
        if (!atomic_load_explicit(&ringPtr->io_active, memory_order_acquire) || !inInputData) {
            return;
        }
        atomic_fetch_add_explicit(&ringPtr->callback_count, 1, memory_order_relaxed);

        UInt32 numBufs = inInputData->mNumberBuffers;
        if (numBufs == 0) {
            return;
        }

        UInt32 skipCh = atomic_load_explicit(&ringPtr->skip_input_channels, memory_order_relaxed);
        UInt32 bufIdx = 0;
        while (bufIdx < numBufs && skipCh > 0) {
            UInt32 bCh = inInputData->mBuffers[bufIdx].mNumberChannels;
            if (bCh <= skipCh) {
                skipCh -= bCh;
                bufIdx++;
            } else {
                break;
            }
        }
        if (bufIdx >= numBufs) {
            return;
        }

        const AudioBuffer *b0 = &inInputData->mBuffers[bufIdx];
        if (!b0->mData || b0->mDataByteSize == 0) {
            return;
        }

        BOOL anyNonZero = NO;
        UInt32 ch0 = b0->mNumberChannels > 0 ? b0->mNumberChannels : 1;
        UInt32 floats0 = b0->mDataByteSize / (UInt32)sizeof(float);
        const float *f0 = (const float *)b0->mData;

        if (ch0 >= 2 && skipCh == 0) {
            // Interleaved stereo (or multi-channel)
            UInt32 frames = floats0 / ch0;
            for (UInt32 i = 0; i < frames; i++) {
                float s = 0.5f * (f0[i * ch0] + f0[i * ch0 + 1]);
                if (fabsf(s) > 1e-6f) anyNonZero = YES;
                pb_ring_push(ringPtr, s);
            }
        } else if (ch0 >= 2 && skipCh < ch0) {
            // Interleaved buffer with leading duplex channels skipped
            UInt32 frames = floats0 / ch0;
            for (UInt32 i = 0; i < frames; i++) {
                float l = f0[i * ch0 + skipCh];
                float r = (skipCh + 1 < ch0) ? f0[i * ch0 + skipCh + 1] : l;
                float s = 0.5f * (l + r);
                if (fabsf(s) > 1e-6f) anyNonZero = YES;
                pb_ring_push(ringPtr, s);
            }
        } else if (bufIdx + 1 < numBufs &&
                   inInputData->mBuffers[bufIdx + 1].mData &&
                   inInputData->mBuffers[bufIdx + 1].mDataByteSize >= b0->mDataByteSize &&
                   inInputData->mBuffers[bufIdx + 1].mNumberChannels == 1) {
            // Non-interleaved stereo (bufIdx = L, bufIdx + 1 = R)
            const float *f1 = (const float *)inInputData->mBuffers[bufIdx + 1].mData;
            for (UInt32 i = 0; i < floats0; i++) {
                float s = 0.5f * (f0[i] + f1[i]);
                if (fabsf(s) > 1e-6f) anyNonZero = YES;
                pb_ring_push(ringPtr, s);
            }
        } else {
            // Mono stream
            for (UInt32 i = 0; i < floats0; i++) {
                float s = f0[i];
                if (fabsf(s) > 1e-6f) anyNonZero = YES;
                pb_ring_push(ringPtr, s);
            }
        }

        if (anyNonZero) {
            atomic_fetch_add_explicit(&ringPtr->nonzero_callbacks, 1, memory_order_relaxed);
        }
    });

    if (st != noErr || ioProc == NULL) {
        atomic_store_explicit(&_ring->io_active, false, memory_order_release);
        AudioHardwareDestroyAggregateDevice(aggID);
        destroyFn(tapID);
        if (errorOut) *errorOut = [NSString stringWithFormat:@"AudioDeviceCreateIOProcIDWithBlock failed (OSStatus %d)", (int)st];
        return NO;
    }

    st = AudioDeviceStart(aggID, ioProc);
    if (st != noErr) {
        atomic_store_explicit(&_ring->io_active, false, memory_order_release);
        AudioDeviceDestroyIOProcID(aggID, ioProc);
        AudioHardwareDestroyAggregateDevice(aggID);
        destroyFn(tapID);
        if (errorOut) *errorOut = [NSString stringWithFormat:@"AudioDeviceStart failed (OSStatus %d)", (int)st];
        return NO;
    }

    _tapID = tapID;
    _aggregateID = aggID;
    _ioProcID = ioProc;
    _watchedOutputDev = outDev;
    _activeOutputUID = [outUID copy];
    _activeSampleRate = rate;
    _running = YES;
    [_lastError release];
    _lastError = nil;

    // Register C-function property listeners with permanent alive flags
    PBAudioTapListenerCtx *outCtx = (PBAudioTapListenerCtx *)calloc(1, sizeof(PBAudioTapListenerCtx));
    if (outCtx) {
        atomic_init(&outCtx->alive, true);
        outCtx->bridge = (void *)self;
        AudioObjectPropertyAddress addr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        if (AudioObjectAddPropertyListener(kAudioObjectSystemObject, &addr, pb_default_output_listener, outCtx) == noErr) {
            _defaultOutCtx = outCtx;
        } else {
            free(outCtx);
        }
    }
    PBAudioTapListenerCtx *rateCtx = (PBAudioTapListenerCtx *)calloc(1, sizeof(PBAudioTapListenerCtx));
    if (rateCtx) {
        atomic_init(&rateCtx->alive, true);
        rateCtx->bridge = (void *)self;
        AudioObjectPropertyAddress addr = {
            kAudioDevicePropertyNominalSampleRate,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        if (AudioObjectAddPropertyListener(_aggregateID, &addr, pb_sample_rate_listener, rateCtx) == noErr) {
            _rateCtx = rateCtx;
        } else {
            free(rateCtx);
        }
    }

    return YES;
}

- (void)scheduleRebuild:(NSString *)why onlyIfChanged:(BOOL)onlyIfChanged {
    (void)why;
    dispatch_async(_ctrlQueue, ^{
        if (!_running) {
            return;
        }
        uint64_t gen = ++_rebuildGen;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.5 * NSEC_PER_SEC)), _ctrlQueue, ^{
            if (!_running || gen != _rebuildGen) {
                return;
            }
            AudioObjectID curOut = pb_default_output_device();
            NSString *curUID = pb_audio_obj_string(curOut, kAudioDevicePropertyDeviceUID) ?: @"";
            Float64 curRate = pb_device_nominal_rate(_aggregateID);
            if (curRate <= 0.0) {
                curRate = pb_device_nominal_rate(curOut);
            }
            if (onlyIfChanged && _activeOutputUID && [curUID isEqualToString:_activeOutputUID] && fabs(curRate - _activeSampleRate) < 1.0) {
                return;
            }
            NSString *err = nil;
            NSString *savedFilter = [[_appFilter copy] autorelease];
            if (![self startCaptureLocked:savedFilter errorOut:&err] && err) {
                [_lastError release];
                _lastError = [err copy];
            }
        });
    });
}

- (NSDictionary *)statusDictLocked {
    BOOL avail = pb_tap_api_available(NULL, NULL);
    AudioObjectID outDev = pb_default_output_device();
    NSString *outName = pb_audio_obj_string(outDev, kAudioObjectPropertyName) ?: @"Unknown Output";
    NSString *transport = pb_transport_string(outDev);
    Float64 rate = _running && _activeSampleRate > 0.0 ? _activeSampleRate : pb_device_nominal_rate(outDev);
    if (rate <= 0.0) {
        rate = 48000.0;
    }
    UInt32 latFrames = pb_device_output_latency_frames(outDev);
    UInt32 latMs = (UInt32)llround(((double)latFrames * 1000.0) / rate);
    UInt32 recDelay = 0;
    if ([transport isEqualToString:@"bluetooth"] || [transport isEqualToString:@"bluetoothLe"] || [transport isEqualToString:@"airplay"]) {
        if (latMs > 30) {
            UInt32 d = latMs - 30;
            recDelay = d > 400 ? 400 : d;
        } else {
            recDelay = 150;
        }
    }
    uint64_t cbs = _ring ? atomic_load_explicit(&_ring->callback_count, memory_order_relaxed) : 0;
    uint64_t nz = _ring ? atomic_load_explicit(&_ring->nonzero_callbacks, memory_order_relaxed) : 0;
    BOOL silentSuspected = _running && cbs > 30 && nz == 0;
    NSArray<NSDictionary *> *apps = pb_list_audio_apps(NULL, nil);

    return @{
        @"supported" : avail ? @YES : @NO,
        @"running" : _running ? @YES : @NO,
        @"permission" : pb_tcc_permission_string(),
        @"silentSuspected" : silentSuspected ? @YES : @NO,
        @"sampleRate" : @(rate),
        @"outputName" : outName,
        @"outputTransport" : transport,
        @"outputLatencyMs" : @(latMs),
        @"recommendedDelayMs" : @(recDelay),
        @"appFilter" : _appFilter ?: @"",
        @"callbackCount" : @(cbs),
        @"nonzeroCallbacks" : @(nz),
        @"lastError" : _lastError ? _lastError : [NSNull null],
        @"apps" : apps,
    };
}

- (NSDictionary *)statusDict {
    __block NSDictionary *res = nil;
    dispatch_sync(_ctrlQueue, ^{
        res = [[self statusDictLocked] retain];
    });
    return [res autorelease];
}

- (NSDictionary *)startWithFilter:(NSString *)appFilter {
    __block NSDictionary *res = nil;
    dispatch_sync(_ctrlQueue, ^{
        NSString *err = nil;
        BOOL ok = [self startCaptureLocked:appFilter errorOut:&err];
        if (!ok && err) {
            [_lastError release];
            _lastError = [err copy];
        }
        NSMutableDictionary *d = [[[self statusDictLocked] mutableCopy] autorelease];
        d[@"ok"] = ok ? @YES : @NO;
        if (!ok && err) {
            d[@"error"] = err;
        }
        res = [d retain];
    });
    return [res autorelease];
}

- (NSDictionary *)stop {
    __block NSDictionary *res = nil;
    dispatch_sync(_ctrlQueue, ^{
        _rebuildGen++;
        [self teardownLocked];
        NSMutableDictionary *d = [[[self statusDictLocked] mutableCopy] autorelease];
        d[@"ok"] = @YES;
        res = [d retain];
    });
    return [res autorelease];
}

- (size_t)drainSamples:(float *)out maxSamples:(size_t)maxSamples outRateHz:(uint32_t *)outRateHz {
    if (!out || maxSamples == 0 || !_ring) {
        return 0;
    }
    if (outRateHz) {
        *outRateHz = (uint32_t)atomic_load_explicit(&_ring->sample_rate_hz, memory_order_acquire);
    }
    uint64_t r = atomic_load_explicit(&_ring->read_idx, memory_order_relaxed);
    uint64_t w = atomic_load_explicit(&_ring->write_idx, memory_order_acquire);
    uint64_t avail = (w >= r) ? (w - r) : 0;
    if (avail > PB_RING_CAP) {
        r = w - PB_RING_CAP;
        avail = PB_RING_CAP;
    }
    size_t toRead = (size_t)(avail < (uint64_t)maxSamples ? avail : (uint64_t)maxSamples);
    for (size_t i = 0; i < toRead; i++) {
        out[i] = _ring->samples[(r + i) & PB_RING_MASK];
    }
    atomic_store_explicit(&_ring->read_idx, r + toRead, memory_order_release);
    return toRead;
}

@end

void pb_audio_tap_free_str(char *s) {
    if (s) {
        free(s);
    }
}

char *pb_audio_tap_status_json(void) {
    @autoreleasepool {
        @try {
            NSDictionary *d = [[PBAudioTapBridge shared] statusDict];
            return pb_tap_json_cstr(d);
        } @catch (NSException *ex) {
            return pb_tap_json_cstr(@{
                @"supported" : @NO,
                @"running" : @NO,
                @"permission" : @"unknown",
                @"silentSuspected" : @NO,
                @"lastError" : [ex reason] ?: @"Audio tap status error",
                @"apps" : @[],
            });
        }
    }
}

char *pb_audio_tap_start_json(const char *app_filter_cstr) {
    @autoreleasepool {
        @try {
            NSString *filter = app_filter_cstr ? [NSString stringWithUTF8String:app_filter_cstr] : @"";
            NSDictionary *d = [[PBAudioTapBridge shared] startWithFilter:filter];
            return pb_tap_json_cstr(d);
        } @catch (NSException *ex) {
            return pb_tap_json_cstr(@{
                @"ok" : @NO,
                @"error" : [ex reason] ?: @"Audio tap start error",
            });
        }
    }
}

char *pb_audio_tap_stop_json(void) {
    @autoreleasepool {
        @try {
            NSDictionary *d = [[PBAudioTapBridge shared] stop];
            return pb_tap_json_cstr(d);
        } @catch (NSException *ex) {
            return pb_tap_json_cstr(@{
                @"ok" : @NO,
                @"error" : [ex reason] ?: @"Audio tap stop error",
            });
        }
    }
}

size_t pb_audio_tap_drain(float *out_samples, size_t max_samples, uint32_t *out_sample_rate_hz) {
    @autoreleasepool {
        @try {
            return [[PBAudioTapBridge shared] drainSamples:out_samples maxSamples:max_samples outRateHz:out_sample_rate_hz];
        } @catch (NSException *ex) {
            (void)ex;
            return 0;
        }
    }
}
