#import <CoreBluetooth/CoreBluetooth.h>
#import <Foundation/Foundation.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

static char *pb_ble_json_cstr(id obj) {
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

static char *pb_ble_err_json(NSString *msg) {
    return pb_ble_json_cstr(@{
        @"ok" : @NO,
        @"error" : msg ? msg : @"Unknown Bluetooth error",
    });
}

static NSString *pb_ble_auth_string(void) {
    if (@available(macOS 10.15, *)) {
        CBManagerAuthorization auth = [CBManager authorization];
        switch (auth) {
            case CBManagerAuthorizationAllowedAlways: return @"allowed";
            case CBManagerAuthorizationDenied: return @"denied";
            case CBManagerAuthorizationRestricted: return @"restricted";
            case CBManagerAuthorizationNotDetermined: return @"notDetermined";
            default: return @"unknown";
        }
    }
    return @"allowed";
}

static NSString *pb_ble_state_string(CBManagerState state) {
    switch (state) {
        case CBManagerStatePoweredOn: return @"poweredOn";
        case CBManagerStatePoweredOff: return @"poweredOff";
        case CBManagerStateUnauthorized: return @"unauthorized";
        case CBManagerStateUnsupported: return @"unsupported";
        case CBManagerStateResetting: return @"resetting";
        case CBManagerStateUnknown:
        default: return @"unknown";
    }
}

static BOOL pb_ble_is_led_name(NSString *name) {
    if (!name || [name length] == 0) {
        return NO;
    }
    NSString *up = [name uppercaseString];
    return [up hasPrefix:@"LEDDMX"]
        || [up hasPrefix:@"LEDBLE"]
        || [up hasPrefix:@"LEDSMART"]
        || [up hasPrefix:@"LEDSTAGE"]
        || [up hasPrefix:@"LEDLIGHT"]
        || [up hasPrefix:@"LED-"]
        || [up hasPrefix:@"LED_"];
}

static BOOL pb_ble_uuid_matches_short(CBUUID *uuid, NSString *shortHex) {
    if (!uuid || !shortHex) {
        return NO;
    }
    NSString *s = [[uuid UUIDString] uppercaseString];
    NSString *target = [shortHex uppercaseString];
    if ([s isEqualToString:target]) {
        return YES;
    }
    NSString *full = [NSString stringWithFormat:@"0000%@-0000-1000-8000-00805F9B34FB", target];
    return [s isEqualToString:full];
}

@interface PBBleConnection : NSObject
@property (nonatomic, retain) CBPeripheral *peripheral;
@property (nonatomic, retain) CBCharacteristic *ffe1;
@property (nonatomic, assign) BOOL writeWithoutResponse;
@property (nonatomic, assign) BOOL writeWithResponse;
@property (nonatomic, assign) BOOL triedAllServices;
@property (nonatomic, copy) NSString *name;
@end

@implementation PBBleConnection
- (void)dealloc {
    [_peripheral release];
    [_ffe1 release];
    [_name release];
    [super dealloc];
}
@end

@interface PBBlePendingOp : NSObject
@property (nonatomic, assign) dispatch_semaphore_t sem;
@property (nonatomic, assign) BOOL done;
@property (nonatomic, assign) BOOL ok;
@property (nonatomic, copy) NSString *error;
@end

@implementation PBBlePendingOp
- (instancetype)init {
    self = [super init];
    if (self) {
        _sem = dispatch_semaphore_create(0);
    }
    return self;
}
- (void)completeWithOk:(BOOL)ok error:(NSString *)err {
    if (!_done) {
        _done = YES;
        _ok = ok;
        if (err) {
            self.error = err;
        }
        if (_sem) {
            dispatch_semaphore_signal(_sem);
        }
    }
}
- (void)dealloc {
    if (_sem) {
        dispatch_release(_sem);
        _sem = NULL;
    }
    [_error release];
    [super dealloc];
}
@end

@interface PBBleBridge : NSObject <CBCentralManagerDelegate, CBPeripheralDelegate> {
    dispatch_queue_t _queue;
    CBCentralManager *_central;
    NSMutableDictionary *_discovered;      // uuid -> CBPeripheral
    NSMutableDictionary *_scanResults;     // uuid -> NSMutableDictionary
    NSMutableDictionary *_connections;     // uuid -> PBBleConnection
    NSMutableDictionary *_pendingConnect;  // uuid -> PBBlePendingOp
    NSMutableDictionary *_pendingWrite;    // uuid -> PBBlePendingOp
    NSMutableArray *_stateWaiters;         // PBBlePendingOp
    BOOL _scanning;
    BOOL _scanIncludeAll;
    NSString *_scanTargetUuid;
    PBBlePendingOp *_scanTargetOp;
}
+ (instancetype)sharedIfInitialized;
+ (instancetype)sharedInitialized;
- (NSDictionary *)statusDict;
- (NSArray *)scanWithTimeout:(double)timeout includeAll:(BOOL)includeAll error:(NSString **)outError;
- (NSDictionary *)connectUuid:(NSString *)uuid timeout:(double)timeout;
- (NSDictionary *)disconnectUuid:(NSString *)uuid;
- (BOOL)isConnectedUuid:(NSString *)uuid;
- (NSDictionary *)writeUuid:(NSString *)uuid data:(NSData *)data withResponse:(BOOL)withResponse timeout:(double)timeout;
- (void)disconnectAll;
@end

static PBBleBridge *g_ble_bridge = nil;

@implementation PBBleBridge

+ (instancetype)sharedIfInitialized {
    @synchronized(self) {
        return g_ble_bridge;
    }
}

+ (instancetype)sharedInitialized {
    @synchronized(self) {
        if (!g_ble_bridge) {
            g_ble_bridge = [[PBBleBridge alloc] init];
        }
        return g_ble_bridge;
    }
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _queue = dispatch_queue_create("com.prabhat.hyperdeck.ble", DISPATCH_QUEUE_SERIAL);
        _discovered = [[NSMutableDictionary alloc] init];
        _scanResults = [[NSMutableDictionary alloc] init];
        _connections = [[NSMutableDictionary alloc] init];
        _pendingConnect = [[NSMutableDictionary alloc] init];
        _pendingWrite = [[NSMutableDictionary alloc] init];
        _stateWaiters = [[NSMutableArray alloc] init];
        NSDictionary *opts = @{ CBCentralManagerOptionShowPowerAlertKey : @NO };
        _central = [[CBCentralManager alloc] initWithDelegate:self queue:_queue options:opts];
    }
    return self;
}

- (void)dealloc {
    [_central release];
    [_discovered release];
    [_scanResults release];
    [_connections release];
    [_pendingConnect release];
    [_pendingWrite release];
    [_stateWaiters release];
    [_scanTargetUuid release];
    [_scanTargetOp release];
    if (_queue) {
        dispatch_release(_queue);
        _queue = NULL;
    }
    [super dealloc];
}

- (BOOL)waitUntilReadyTimeout:(double)timeout error:(NSString **)outError {
    PBBlePendingOp *waiter = nil;
    @synchronized(self) {
        CBManagerState st = _central.state;
        if (st == CBManagerStatePoweredOn) {
            return YES;
        }
        if (st == CBManagerStateUnauthorized) {
            if (outError) *outError = @"Bluetooth permission denied for HyperDeck";
            return NO;
        }
        if (st == CBManagerStateUnsupported) {
            if (outError) *outError = @"Bluetooth Low Energy is unsupported on this Mac";
            return NO;
        }
        if (st == CBManagerStatePoweredOff) {
            if (outError) *outError = @"Bluetooth is powered off on this Mac";
            return NO;
        }
        waiter = [[PBBlePendingOp alloc] init];
        [_stateWaiters addObject:waiter];
    }

    int64_t ns = (int64_t)(timeout * (double)NSEC_PER_SEC);
    dispatch_semaphore_wait(waiter.sem, dispatch_time(DISPATCH_TIME_NOW, ns));

    @synchronized(self) {
        [_stateWaiters removeObject:waiter];
    }
    [waiter release];

    CBManagerState st = _central.state;
    if (st == CBManagerStatePoweredOn) {
        return YES;
    }
    if (outError) {
        if (st == CBManagerStateUnauthorized) {
            *outError = @"Bluetooth permission denied for HyperDeck";
        } else if (st == CBManagerStatePoweredOff) {
            *outError = @"Bluetooth is powered off on this Mac";
        } else if (st == CBManagerStateUnsupported) {
            *outError = @"Bluetooth Low Energy is unsupported on this Mac";
        } else {
            *outError = [NSString stringWithFormat:@"Bluetooth adapter not ready (state: %@)", pb_ble_state_string(st)];
        }
    }
    return NO;
}

- (NSDictionary *)statusDict {
    CBManagerState st = _central ? _central.state : CBManagerStateUnknown;
    return @{
        @"initialized" : @YES,
        @"authorization" : pb_ble_auth_string(),
        @"state" : pb_ble_state_string(st),
        @"ready" : (st == CBManagerStatePoweredOn ? @YES : @NO),
    };
}

- (NSArray *)scanWithTimeout:(double)timeout includeAll:(BOOL)includeAll error:(NSString **)outError {
    if (![self waitUntilReadyTimeout:2.5 error:outError]) {
        return nil;
    }
    if (timeout < 0.5) timeout = 0.5;
    if (timeout > 15.0) timeout = 15.0;

    @synchronized(self) {
        [_scanResults removeAllObjects];
        _scanIncludeAll = includeAll;
        _scanning = YES;
    }

    dispatch_sync(_queue, ^{
        [_central scanForPeripheralsWithServices:nil options:@{
            CBCentralManagerScanOptionAllowDuplicatesKey : @YES,
        }];
    });

    [NSThread sleepForTimeInterval:timeout];

    dispatch_sync(_queue, ^{
        [_central stopScan];
    });

    NSArray *sorted = nil;
    @synchronized(self) {
        _scanning = NO;
        NSArray *vals = [_scanResults allValues];
        sorted = [[vals sortedArrayUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
            NSNumber *ra = a[@"rssi"] ?: @(-127);
            NSNumber *rb = b[@"rssi"] ?: @(-127);
            return [rb compare:ra];
        }] retain];
    }
    return [sorted autorelease];
}

- (CBPeripheral *)findOrDiscoverPeripheral:(NSString *)uuidStr timeout:(double)timeout {
    @synchronized(self) {
        CBPeripheral *cached = _discovered[uuidStr];
        if (cached) {
            return [[cached retain] autorelease];
        }
        PBBleConnection *existing = _connections[uuidStr];
        if (existing && existing.peripheral) {
            return [[existing.peripheral retain] autorelease];
        }
    }

    NSUUID *nsuuid = [[NSUUID alloc] initWithUUIDString:uuidStr];
    if (nsuuid) {
        __block CBPeripheral *retrieved = nil;
        dispatch_sync(_queue, ^{
            NSArray *list = [_central retrievePeripheralsWithIdentifiers:@[nsuuid]];
            if ([list count] > 0) {
                retrieved = [list[0] retain];
            }
        });
        [nsuuid release];
        if (retrieved) {
            @synchronized(self) {
                _discovered[uuidStr] = retrieved;
            }
            return [retrieved autorelease];
        }
    }

    // Fallback short discovery scan targeting this peripheral UUID.
    PBBlePendingOp *targetOp = [[PBBlePendingOp alloc] init];
    @synchronized(self) {
        [_scanTargetUuid release];
        _scanTargetUuid = [uuidStr copy];
        [_scanTargetOp release];
        _scanTargetOp = [targetOp retain];
    }

    dispatch_sync(_queue, ^{
        [_central scanForPeripheralsWithServices:nil options:@{
            CBCentralManagerScanOptionAllowDuplicatesKey : @NO,
        }];
    });

    double scanWait = timeout < 3.5 ? timeout : 3.5;
    if (scanWait < 1.0) scanWait = 1.0;
    dispatch_semaphore_wait(targetOp.sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(scanWait * (double)NSEC_PER_SEC)));

    dispatch_sync(_queue, ^{
        if (!_scanning) {
            [_central stopScan];
        }
    });

    CBPeripheral *found = nil;
    @synchronized(self) {
        [_scanTargetUuid release];
        _scanTargetUuid = nil;
        [_scanTargetOp release];
        _scanTargetOp = nil;
        found = [_discovered[uuidStr] retain];
    }
    [targetOp release];
    return [found autorelease];
}

- (NSDictionary *)connectUuid:(NSString *)uuidStr timeout:(double)timeout {
    if (!uuidStr || [uuidStr length] == 0) {
        return @{ @"ok" : @NO, @"error" : @"Missing peripheral UUID" };
    }
    NSString *readyErr = nil;
    if (![self waitUntilReadyTimeout:2.5 error:&readyErr]) {
        return @{ @"ok" : @NO, @"error" : readyErr ?: @"Bluetooth not ready" };
    }
    if (timeout < 2.0) timeout = 2.0;
    if (timeout > 20.0) timeout = 20.0;

    @synchronized(self) {
        PBBleConnection *existing = _connections[uuidStr];
        if (existing && existing.peripheral.state == CBPeripheralStateConnected && existing.ffe1 != nil) {
            return @{
                @"ok" : @YES,
                @"writeWithoutResponse" : (existing.writeWithoutResponse ? @YES : @NO),
                @"writeWithResponse" : (existing.writeWithResponse ? @YES : @NO),
                @"name" : existing.name ?: @"",
            };
        }
    }

    CBPeripheral *peripheral = [self findOrDiscoverPeripheral:uuidStr timeout:timeout * 0.4];
    if (!peripheral) {
        return @{ @"ok" : @NO, @"error" : @"BLE peripheral not found nearby" };
    }

    PBBlePendingOp *op = [[PBBlePendingOp alloc] init];
    @synchronized(self) {
        PBBleConnection *conn = [[PBBleConnection alloc] init];
        conn.peripheral = peripheral;
        conn.name = peripheral.name ?: @"";
        _connections[uuidStr] = conn;
        [conn release];
        _pendingConnect[uuidStr] = op;
    }

    dispatch_sync(_queue, ^{
        peripheral.delegate = self;
        [_central connectPeripheral:peripheral options:nil];
    });

    long timedOut = dispatch_semaphore_wait(
        op.sem,
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)(timeout * (double)NSEC_PER_SEC))
    );

    BOOL ok = NO;
    NSString *errMsg = nil;
    BOOL wnr = NO;
    BOOL wwr = NO;
    NSString *name = @"";

    @synchronized(self) {
        if (_pendingConnect[uuidStr] == op) {
            [_pendingConnect removeObjectForKey:uuidStr];
        }
        if (timedOut != 0 && !op.done) {
            errMsg = @"Timed out connecting to BLE LED device";
        } else if (!op.ok) {
            errMsg = op.error ?: @"Failed to connect to BLE LED device";
        } else {
            PBBleConnection *conn = _connections[uuidStr];
            if (conn && conn.ffe1 != nil) {
                ok = YES;
                wnr = conn.writeWithoutResponse;
                wwr = conn.writeWithResponse;
                name = conn.name ?: @"";
            } else {
                errMsg = @"GATT characteristic FFE1 not found on device";
            }
        }
    }

    [op release];

    if (!ok) {
        dispatch_sync(_queue, ^{
            [_central cancelPeripheralConnection:peripheral];
        });
        @synchronized(self) {
            [_connections removeObjectForKey:uuidStr];
        }
        return @{ @"ok" : @NO, @"error" : errMsg ?: @"Connection failed" };
    }

    return @{
        @"ok" : @YES,
        @"writeWithoutResponse" : (wnr ? @YES : @NO),
        @"writeWithResponse" : (wwr ? @YES : @NO),
        @"name" : name,
    };
}

- (NSDictionary *)disconnectUuid:(NSString *)uuidStr {
    if (!uuidStr || [uuidStr length] == 0) {
        return @{ @"ok" : @YES };
    }
    CBPeripheral *peripheral = nil;
    @synchronized(self) {
        PBBleConnection *conn = _connections[uuidStr];
        if (conn && conn.peripheral) {
            peripheral = [conn.peripheral retain];
        }
        [_connections removeObjectForKey:uuidStr];
        PBBlePendingOp *cop = _pendingConnect[uuidStr];
        if (cop) {
            [cop completeWithOk:NO error:@"Disconnected"];
            [_pendingConnect removeObjectForKey:uuidStr];
        }
        PBBlePendingOp *wop = _pendingWrite[uuidStr];
        if (wop) {
            [wop completeWithOk:NO error:@"Disconnected"];
            [_pendingWrite removeObjectForKey:uuidStr];
        }
    }
    if (peripheral) {
        dispatch_sync(_queue, ^{
            peripheral.delegate = nil;
            [_central cancelPeripheralConnection:peripheral];
        });
        [peripheral release];
    }
    return @{ @"ok" : @YES };
}

- (BOOL)isConnectedUuid:(NSString *)uuidStr {
    if (!uuidStr || [uuidStr length] == 0) {
        return NO;
    }
    @synchronized(self) {
        PBBleConnection *conn = _connections[uuidStr];
        return conn != nil
            && conn.peripheral != nil
            && conn.peripheral.state == CBPeripheralStateConnected
            && conn.ffe1 != nil;
    }
}

- (NSDictionary *)writeUuid:(NSString *)uuidStr data:(NSData *)data withResponse:(BOOL)withResponse timeout:(double)timeout {
    if (!uuidStr || !data || [data length] == 0) {
        return @{ @"ok" : @NO, @"error" : @"Invalid BLE write arguments" };
    }
    CBPeripheral *peripheral = nil;
    CBCharacteristic *ffe1 = nil;
    BOOL useWithResponse = withResponse;

    @synchronized(self) {
        PBBleConnection *conn = _connections[uuidStr];
        if (!conn || !conn.peripheral || conn.peripheral.state != CBPeripheralStateConnected || !conn.ffe1) {
            return @{ @"ok" : @NO, @"error" : @"BLE device is not connected" };
        }
        peripheral = [conn.peripheral retain];
        ffe1 = [conn.ffe1 retain];
        if (!withResponse && !conn.writeWithoutResponse && conn.writeWithResponse) {
            useWithResponse = YES;
        }
    }

    if (!useWithResponse) {
        dispatch_sync(_queue, ^{
            [peripheral writeValue:data forCharacteristic:ffe1 type:CBCharacteristicWriteWithoutResponse];
        });
        [peripheral release];
        [ffe1 release];
        return @{ @"ok" : @YES };
    }

    if (timeout < 0.5) timeout = 0.5;
    if (timeout > 10.0) timeout = 10.0;

    PBBlePendingOp *wop = [[PBBlePendingOp alloc] init];
    @synchronized(self) {
        _pendingWrite[uuidStr] = wop;
    }

    dispatch_sync(_queue, ^{
        [peripheral writeValue:data forCharacteristic:ffe1 type:CBCharacteristicWriteWithResponse];
    });

    long timedOut = dispatch_semaphore_wait(
        wop.sem,
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)(timeout * (double)NSEC_PER_SEC))
    );

    BOOL ok = NO;
    NSString *errMsg = nil;
    @synchronized(self) {
        if (_pendingWrite[uuidStr] == wop) {
            [_pendingWrite removeObjectForKey:uuidStr];
        }
        if (timedOut != 0 && !wop.done) {
            errMsg = @"Timed out writing to BLE characteristic FFE1";
        } else {
            ok = wop.ok;
            errMsg = wop.error;
        }
    }

    [wop release];
    [peripheral release];
    [ffe1 release];

    if (!ok) {
        return @{ @"ok" : @NO, @"error" : errMsg ?: @"BLE write failed" };
    }
    return @{ @"ok" : @YES };
}

- (void)disconnectAll {
    NSArray *keys = nil;
    @synchronized(self) {
        keys = [[_connections allKeys] copy];
    }
    for (NSString *uuid in keys) {
        [self disconnectUuid:uuid];
    }
    [keys release];
}

#pragma mark - CBCentralManagerDelegate

- (void)centralManagerDidUpdateState:(CBCentralManager *)central {
    CBManagerState st = central.state;
    if (st == CBManagerStateUnknown || st == CBManagerStateResetting) {
        return;
    }
    @synchronized(self) {
        for (PBBlePendingOp *w in _stateWaiters) {
            [w completeWithOk:(st == CBManagerStatePoweredOn) error:nil];
        }
        if (st != CBManagerStatePoweredOn) {
            for (NSString *uuid in [_pendingConnect allKeys]) {
                PBBlePendingOp *op = _pendingConnect[uuid];
                [op completeWithOk:NO error:@"Bluetooth turned off or unavailable"];
            }
            [_pendingConnect removeAllObjects];
            [_connections removeAllObjects];
        }
    }
}

- (void)centralManager:(CBCentralManager *)central
 didDiscoverPeripheral:(CBPeripheral *)peripheral
     advertisementData:(NSDictionary<NSString *, id> *)advertisementData
                  RSSI:(NSNumber *)RSSI {
    NSString *uuidStr = [peripheral.identifier UUIDString];
    if (!uuidStr) return;

    NSString *localName = advertisementData[CBAdvertisementDataLocalNameKey];
    if (localName && ![localName isKindOfClass:[NSString class]]) {
        localName = nil;
    }
    NSString *name = (localName && [localName length] > 0) ? localName : (peripheral.name ?: @"");
    NSArray<CBUUID *> *serviceUuids = advertisementData[CBAdvertisementDataServiceUUIDsKey];
    NSMutableArray *svcStrings = [NSMutableArray array];
    BOOL hasFfe0 = NO;
    for (CBUUID *su in serviceUuids) {
        NSString *u = [[su UUIDString] uppercaseString];
        if (u) {
            [svcStrings addObject:u];
        }
        if (pb_ble_uuid_matches_short(su, @"FFE0")) {
            hasFfe0 = YES;
        }
    }

    @synchronized(self) {
        _discovered[uuidStr] = peripheral;

        if (_scanTargetUuid && [_scanTargetUuid caseInsensitiveCompare:uuidStr] == NSOrderedSame && _scanTargetOp) {
            [_scanTargetOp completeWithOk:YES error:nil];
        }

        if (_scanning) {
            BOOL matched = _scanIncludeAll || hasFfe0 || pb_ble_is_led_name(name);
            if (matched) {
                NSDictionary *prev = _scanResults[uuidStr];
                NSString *bestName = [name length] > 0 ? name : (prev[@"name"] ?: @"");
                NSArray *bestSvcs = [svcStrings count] > 0 ? svcStrings : (prev[@"services"] ?: @[]);
                int rssiVal = RSSI ? [RSSI intValue] : -100;
                if (rssiVal == 127) rssiVal = -100;
                BOOL anyFfe0 = hasFfe0 || [prev[@"hasFfe0"] boolValue];
                _scanResults[uuidStr] = @{
                    @"peripheralId" : uuidStr,
                    @"name" : bestName,
                    @"rssi" : @(rssiVal),
                    @"services" : bestSvcs,
                    @"hasFfe0" : (anyFfe0 ? @YES : @NO),
                };
            }
        }
    }
}

- (void)centralManager:(CBCentralManager *)central didConnectPeripheral:(CBPeripheral *)peripheral {
    peripheral.delegate = self;
    [peripheral discoverServices:@[[CBUUID UUIDWithString:@"FFE0"]]];
}

- (void)centralManager:(CBCentralManager *)central
didFailToConnectPeripheral:(CBPeripheral *)peripheral
                 error:(NSError *)error {
    NSString *uuidStr = [peripheral.identifier UUIDString];
    @synchronized(self) {
        PBBlePendingOp *op = _pendingConnect[uuidStr];
        if (op) {
            [op completeWithOk:NO error:(error ? [error localizedDescription] : @"Failed to connect")];
        }
        [_connections removeObjectForKey:uuidStr];
    }
}

- (void)centralManager:(CBCentralManager *)central
didDisconnectPeripheral:(CBPeripheral *)peripheral
                 error:(NSError *)error {
    NSString *uuidStr = [peripheral.identifier UUIDString];
    @synchronized(self) {
        [_connections removeObjectForKey:uuidStr];
        PBBlePendingOp *cop = _pendingConnect[uuidStr];
        if (cop) {
            [cop completeWithOk:NO error:(error ? [error localizedDescription] : @"Device disconnected")];
        }
        PBBlePendingOp *wop = _pendingWrite[uuidStr];
        if (wop) {
            [wop completeWithOk:NO error:(error ? [error localizedDescription] : @"Device disconnected")];
        }
    }
}

#pragma mark - CBPeripheralDelegate

- (void)peripheral:(CBPeripheral *)peripheral didDiscoverServices:(NSError *)error {
    NSString *uuidStr = [peripheral.identifier UUIDString];
    if (error) {
        @synchronized(self) {
            PBBlePendingOp *op = _pendingConnect[uuidStr];
            if (op) [op completeWithOk:NO error:[error localizedDescription]];
        }
        return;
    }

    CBService *ffe0 = nil;
    for (CBService *svc in peripheral.services) {
        if (pb_ble_uuid_matches_short(svc.UUID, @"FFE0")) {
            ffe0 = svc;
            break;
        }
    }
    if (ffe0) {
        [peripheral discoverCharacteristics:nil forService:ffe0];
    } else {
        BOOL retryAll = NO;
        @synchronized(self) {
            PBBleConnection *conn = _connections[uuidStr];
            if (conn && !conn.triedAllServices) {
                conn.triedAllServices = YES;
                retryAll = YES;
            }
        }
        if (retryAll) {
            [peripheral discoverServices:nil];
        } else {
            @synchronized(self) {
                PBBlePendingOp *op = _pendingConnect[uuidStr];
                if (op) [op completeWithOk:NO error:@"GATT service FFE0 not found on device"];
            }
        }
    }
}

- (void)peripheral:(CBPeripheral *)peripheral
didDiscoverCharacteristicsForService:(CBService *)service
             error:(NSError *)error {
    NSString *uuidStr = [peripheral.identifier UUIDString];
    if (error) {
        @synchronized(self) {
            PBBlePendingOp *op = _pendingConnect[uuidStr];
            if (op) [op completeWithOk:NO error:[error localizedDescription]];
        }
        return;
    }

    CBCharacteristic *ffe1 = nil;
    CBCharacteristic *fallbackWritable = nil;
    for (CBCharacteristic *ch in service.characteristics) {
        if (pb_ble_uuid_matches_short(ch.UUID, @"FFE1")) {
            ffe1 = ch;
            break;
        }
        CBCharacteristicProperties p = ch.properties;
        if (!fallbackWritable && ((p & CBCharacteristicPropertyWriteWithoutResponse) || (p & CBCharacteristicPropertyWrite))) {
            fallbackWritable = ch;
        }
    }
    if (!ffe1) {
        ffe1 = fallbackWritable;
    }

    if (!ffe1) {
        @synchronized(self) {
            PBBlePendingOp *op = _pendingConnect[uuidStr];
            if (op) [op completeWithOk:NO error:@"Writable GATT characteristic FFE1 not found"];
        }
        return;
    }

    CBCharacteristicProperties props = ffe1.properties;
    BOOL wnr = (props & CBCharacteristicPropertyWriteWithoutResponse) != 0;
    BOOL wwr = (props & CBCharacteristicPropertyWrite) != 0;

    @synchronized(self) {
        PBBleConnection *conn = _connections[uuidStr];
        if (conn) {
            conn.ffe1 = ffe1;
            conn.writeWithoutResponse = wnr;
            conn.writeWithResponse = wwr;
            if (peripheral.name && [peripheral.name length] > 0) {
                conn.name = peripheral.name;
            }
        }
        PBBlePendingOp *op = _pendingConnect[uuidStr];
        if (op) {
            [op completeWithOk:YES error:nil];
        }
    }
}

- (void)peripheral:(CBPeripheral *)peripheral
didWriteValueForCharacteristic:(CBCharacteristic *)characteristic
             error:(NSError *)error {
    NSString *uuidStr = [peripheral.identifier UUIDString];
    @synchronized(self) {
        PBBlePendingOp *wop = _pendingWrite[uuidStr];
        if (wop) {
            if (error) {
                [wop completeWithOk:NO error:[error localizedDescription]];
            } else {
                [wop completeWithOk:YES error:nil];
            }
        }
    }
}

@end

#pragma mark - C ABI

void pb_ble_free_str(char *s) {
    free(s);
}

char *pb_ble_status_json(int init_if_needed) {
    @autoreleasepool {
        @try {
            PBBleBridge *bridge = init_if_needed
                ? [PBBleBridge sharedInitialized]
                : [PBBleBridge sharedIfInitialized];
            if (!bridge) {
                NSString *auth = pb_ble_auth_string();
                return pb_ble_json_cstr(@{
                    @"initialized" : @NO,
                    @"authorization" : auth,
                    @"state" : @"uninitialized",
                    @"ready" : @NO,
                });
            }
            if (init_if_needed) {
                NSString *ignoredErr = nil;
                [bridge waitUntilReadyTimeout:1.5 error:&ignoredErr];
            }
            return pb_ble_json_cstr([bridge statusDict]);
        } @catch (NSException *ex) {
            return pb_ble_err_json([ex reason]);
        }
    }
}

char *pb_ble_scan_json(double timeout_sec, int include_all) {
    @autoreleasepool {
        @try {
            PBBleBridge *bridge = [PBBleBridge sharedInitialized];
            NSString *err = nil;
            NSArray *devices = [bridge scanWithTimeout:timeout_sec includeAll:(include_all != 0) error:&err];
            if (!devices) {
                return pb_ble_err_json(err);
            }
            return pb_ble_json_cstr(@{
                @"ok" : @YES,
                @"devices" : devices,
            });
        } @catch (NSException *ex) {
            return pb_ble_err_json([ex reason]);
        }
    }
}

char *pb_ble_connect_json(const char *uuid_cstr, double timeout_sec) {
    @autoreleasepool {
        @try {
            if (!uuid_cstr) {
                return pb_ble_err_json(@"Missing peripheral UUID");
            }
            NSString *uuid = [NSString stringWithUTF8String:uuid_cstr];
            PBBleBridge *bridge = [PBBleBridge sharedInitialized];
            return pb_ble_json_cstr([bridge connectUuid:uuid timeout:timeout_sec]);
        } @catch (NSException *ex) {
            return pb_ble_err_json([ex reason]);
        }
    }
}

char *pb_ble_disconnect_json(const char *uuid_cstr) {
    @autoreleasepool {
        @try {
            if (!uuid_cstr) {
                return pb_ble_json_cstr(@{ @"ok" : @YES });
            }
            PBBleBridge *bridge = [PBBleBridge sharedIfInitialized];
            if (!bridge) {
                return pb_ble_json_cstr(@{ @"ok" : @YES });
            }
            NSString *uuid = [NSString stringWithUTF8String:uuid_cstr];
            return pb_ble_json_cstr([bridge disconnectUuid:uuid]);
        } @catch (NSException *ex) {
            return pb_ble_err_json([ex reason]);
        }
    }
}

int pb_ble_is_connected(const char *uuid_cstr) {
    @autoreleasepool {
        @try {
            if (!uuid_cstr) return 0;
            PBBleBridge *bridge = [PBBleBridge sharedIfInitialized];
            if (!bridge) return 0;
            NSString *uuid = [NSString stringWithUTF8String:uuid_cstr];
            return [bridge isConnectedUuid:uuid] ? 1 : 0;
        } @catch (NSException *ex) {
            (void)ex;
            return 0;
        }
    }
}

char *pb_ble_write_ffe1_json(
    const char *uuid_cstr,
    const uint8_t *data,
    size_t len,
    int with_response,
    double timeout_sec
) {
    @autoreleasepool {
        @try {
            if (!uuid_cstr || !data || len == 0) {
                return pb_ble_err_json(@"Invalid write payload");
            }
            PBBleBridge *bridge = [PBBleBridge sharedIfInitialized];
            if (!bridge) {
                return pb_ble_err_json(@"Bluetooth is not initialized");
            }
            NSString *uuid = [NSString stringWithUTF8String:uuid_cstr];
            NSData *payload = [NSData dataWithBytes:data length:len];
            return pb_ble_json_cstr([bridge writeUuid:uuid
                                                 data:payload
                                         withResponse:(with_response != 0)
                                              timeout:timeout_sec]);
        } @catch (NSException *ex) {
            return pb_ble_err_json([ex reason]);
        }
    }
}

void pb_ble_disconnect_all(void) {
    @autoreleasepool {
        @try {
            PBBleBridge *bridge = [PBBleBridge sharedIfInitialized];
            if (bridge) {
                [bridge disconnectAll];
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}
