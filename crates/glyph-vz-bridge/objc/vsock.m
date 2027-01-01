#import "vz_internal.h"

@interface GlyphVsockListenerDelegate : NSObject <VZVirtioSocketListenerDelegate> {
@public
    uint32_t _port;
    VzVsockAcceptCallback _acceptCb;
    void *_userdata;
}
@property (nonatomic, weak) GlyphVmBox *owner;
@end

@implementation GlyphVsockListenerDelegate

- (BOOL)listener:(VZVirtioSocketListener *)listener
shouldAcceptNewConnection:(VZVirtioSocketConnection *)connection
fromSocketDevice:(VZVirtioSocketDevice *)socketDevice {
    (void)listener;
    (void)socketDevice;

    GlyphVmBox *box = self.owner;
    if (box == nil || atomic_load(&box->_destroyed) || _acceptCb == NULL) {
        return NO;
    }

    int fd = connection.fileDescriptor;
    if (fd < 0) {
        return NO;
    }

    /* SDK invariant #2: retain VZVirtioSocketConnection in handle table until Rust closes it. */
    os_unfair_lock_lock(&box->_vsockLock);
    uint64_t connId = box->_nextConnId++;
    box.vsockConnections[@(connId)] = connection;
    os_unfair_lock_unlock(&box->_vsockLock);

    /* Non-blocking handoff to Rust (never block vm.queue). */
    _acceptCb(_userdata, _port, connId, (int32_t)fd);
    return YES;
}

@end

static VZVirtioSocketDevice * _Nullable glyph_socket_device_on_queue(GlyphVmBox *box) {
    for (VZSocketDevice *dev in box.vm.socketDevices) {
        if ([dev isKindOfClass:[VZVirtioSocketDevice class]]) {
            return (VZVirtioSocketDevice *)dev;
        }
    }
    return nil;
}

@interface GlyphVsockConnectWait : NSObject {
@public
    os_unfair_lock _lock;
    BOOL _timedOut;
    VZVirtioSocketConnection *_conn;
    NSError *_err;
    BOOL _missingDev;
}
@end

@implementation GlyphVsockConnectWait
- (instancetype)init {
    self = [super init];
    if (self) {
        _lock = OS_UNFAIR_LOCK_INIT;
    }
    return self;
}
@end

int32_t vz_vsock_connect(
    VzVmHandle *vm,
    uint32_t port,
    uint64_t *out_conn_id,
    int32_t *out_fd,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil || out_conn_id == NULL || out_fd == NULL) {
            glyph_write_err(err_buf, err_cap, @"null argument to vz_vsock_connect");
            return VZ_ERR_INVALID_ARG;
        }
        *out_conn_id = 0;
        *out_fd = -1;

        if (dispatch_get_specific(kGlyphVmQueueKey) == (__bridge void *)box.vmQueue) {
            glyph_write_err(err_buf, err_cap, @"cannot invoke vz_vsock_connect from vm.queue");
            return VZ_ERR_STATE;
        }

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        GlyphVsockConnectWait *wait = [[GlyphVsockConnectWait alloc] init];

        dispatch_async(box.vmQueue, ^{
            VZVirtioSocketDevice *sockDev = glyph_socket_device_on_queue(box);
            if (sockDev == nil) {
                os_unfair_lock_lock(&wait->_lock);
                wait->_missingDev = YES;
                os_unfair_lock_unlock(&wait->_lock);
                dispatch_semaphore_signal(sem);
                return;
            }
            [sockDev connectToPort:port
                 completionHandler:^(VZVirtioSocketConnection * _Nullable c, NSError * _Nullable err) {
                     BOOL closeNow = NO;
                     os_unfair_lock_lock(&wait->_lock);
                     if (wait->_timedOut) {
                         closeNow = YES;
                     } else {
                         wait->_conn = c;
                         wait->_err = err;
                     }
                     os_unfair_lock_unlock(&wait->_lock);
                     if (closeNow && c != nil) {
                         [c close];
                     }
                     dispatch_semaphore_signal(sem);
                 }];
        });
        long waited = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 10LL * NSEC_PER_SEC));
        VZVirtioSocketConnection *conn = nil;
        NSError *connErr = nil;
        BOOL missingDev = NO;
        BOOL timedOut = NO;
        os_unfair_lock_lock(&wait->_lock);
        if (waited != 0) {
            wait->_timedOut = YES;
            timedOut = YES;
        } else {
            conn = wait->_conn;
            connErr = wait->_err;
            missingDev = wait->_missingDev;
            wait->_conn = nil;
            wait->_err = nil;
        }
        os_unfair_lock_unlock(&wait->_lock);

        if (timedOut) {
            glyph_write_err(err_buf, err_cap, @"timed out waiting for vsock connectToPort:");
            return VZ_ERR_INTERNAL;
        }
        if (missingDev) {
            glyph_write_err(err_buf, err_cap, @"no VZVirtioSocketDevice configured on VM");
            return VZ_ERR_UNSUPPORTED;
        }
        if (conn == nil) {
            glyph_write_err(
                err_buf,
                err_cap,
                connErr ? connErr.localizedDescription : @"vsock connect failed"
            );
            return glyph_status_from_nserror(connErr, VZ_ERR_INTERNAL);
        }

        int fd = conn.fileDescriptor;
        if (fd < 0) {
            [conn close];
            glyph_write_err(err_buf, err_cap, @"vsock connection returned invalid fileDescriptor");
            return VZ_ERR_INTERNAL;
        }

        /* SDK invariant #2: retain connection in handle table until vz_vsock_close. */
        os_unfair_lock_lock(&box->_vsockLock);
        uint64_t connId = box->_nextConnId++;
        box.vsockConnections[@(connId)] = conn;
        os_unfair_lock_unlock(&box->_vsockLock);

        *out_conn_id = connId;
        *out_fd = (int32_t)fd;
        return VZ_OK;
    }
}

int32_t vz_vsock_listen(
    VzVmHandle *vm,
    uint32_t port,
    VzVsockAcceptCallback accept_cb,
    void *accept_userdata,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil || accept_cb == NULL) {
            glyph_write_err(err_buf, err_cap, @"null argument to vz_vsock_listen");
            return VZ_ERR_INVALID_ARG;
        }

        GlyphVsockListenerDelegate *delegate = [[GlyphVsockListenerDelegate alloc] init];
        delegate.owner = box;
        delegate->_port = port;
        delegate->_acceptCb = accept_cb;
        delegate->_userdata = accept_userdata;

        VZVirtioSocketListener *listener = [[VZVirtioSocketListener alloc] init];
        listener.delegate = delegate;

        __block BOOL ok = NO;
        glyph_dispatch_sync_vm(box.vmQueue, ^{
            VZVirtioSocketDevice *sockDev = glyph_socket_device_on_queue(box);
            if (sockDev == nil) {
                return;
            }
            os_unfair_lock_lock(&box->_vsockLock);
            box.vsockDelegates[@(port)] = delegate;
            box.vsockListeners[@(port)] = listener;
            os_unfair_lock_unlock(&box->_vsockLock);

            [sockDev setSocketListener:listener forPort:port];
            ok = YES;
        });

        if (!ok) {
            glyph_write_err(err_buf, err_cap, @"no VZVirtioSocketDevice configured on VM");
            return VZ_ERR_UNSUPPORTED;
        }
        return VZ_OK;
    }
}

int32_t vz_vsock_unlisten(VzVmHandle *vm, uint32_t port, char *err_buf, size_t err_cap) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil) {
            glyph_write_err(err_buf, err_cap, @"null VzVmHandle");
            return VZ_ERR_INVALID_ARG;
        }

        glyph_dispatch_sync_vm(box.vmQueue, ^{
            VZVirtioSocketDevice *sockDev = glyph_socket_device_on_queue(box);
            if (sockDev != nil) {
                [sockDev removeSocketListenerForPort:port];
            }
            os_unfair_lock_lock(&box->_vsockLock);
            [box.vsockListeners removeObjectForKey:@(port)];
            [box.vsockDelegates removeObjectForKey:@(port)];
            os_unfair_lock_unlock(&box->_vsockLock);
        });
        return VZ_OK;
    }
}

void vz_vsock_close(VzVmHandle *vm, uint64_t conn_id) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil || conn_id == 0) {
            return;
        }
        VZVirtioSocketConnection *conn = nil;
        os_unfair_lock_lock(&box->_vsockLock);
        conn = box.vsockConnections[@(conn_id)];
        [box.vsockConnections removeObjectForKey:@(conn_id)];
        os_unfair_lock_unlock(&box->_vsockLock);

        if (conn != nil) {
            [conn close];
        }
    }
}

void glyph_vsock_cleanup_box(GlyphVmBox *box) {
    if (box == nil) {
        return;
    }
    NSArray<NSNumber *> *ports = nil;
    NSArray<VZVirtioSocketConnection *> *conns = nil;

    os_unfair_lock_lock(&box->_vsockLock);
    ports = box.vsockListeners.allKeys;
    conns = box.vsockConnections.allValues;
    [box.vsockConnections removeAllObjects];
    [box.vsockListeners removeAllObjects];
    [box.vsockDelegates removeAllObjects];
    os_unfair_lock_unlock(&box->_vsockLock);

    for (VZVirtioSocketConnection *c in conns) {
        [c close];
    }

    if (ports.count > 0 && box.vm != nil && box.vmQueue != nil) {
        glyph_dispatch_sync_vm(box.vmQueue, ^{
            VZVirtioSocketDevice *sockDev = glyph_socket_device_on_queue(box);
            if (sockDev != nil) {
                for (NSNumber *p in ports) {
                    [sockDev removeSocketListenerForPort:p.unsignedIntValue];
                }
            }
        });
    }
}
