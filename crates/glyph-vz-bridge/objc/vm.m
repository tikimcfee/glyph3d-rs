#import "vz_internal.h"
#include <string.h>
#include <unistd.h>

const void *const kGlyphVmQueueKey = &kGlyphVmQueueKey;

void glyph_write_err(char * _Nullable err_buf, size_t err_cap, NSString *msg) {
    if (err_buf == NULL || err_cap == 0) {
        return;
    }
    const char *utf8 = msg ? msg.UTF8String : "unknown Virtualization error";
    if (utf8 == NULL) {
        utf8 = "unknown Virtualization error";
    }
    strlcpy(err_buf, utf8, err_cap);
}

int32_t glyph_status_from_nserror(NSError * _Nullable err, int32_t fallback_code) {
    if (err == nil) {
        return fallback_code;
    }
    if ([err.domain isEqualToString:VZErrorDomain]) {
        switch ((VZErrorCode)err.code) {
            case VZErrorInvalidVirtualMachineConfiguration:
                return VZ_ERR_CONFIG;
            case VZErrorInvalidVirtualMachineState:
            case VZErrorInvalidVirtualMachineStateTransition:
                return VZ_ERR_STATE;
            case VZErrorSave:
                return VZ_ERR_SAVE;
            case VZErrorRestore:
                return VZ_ERR_RESTORE;
            case VZErrorNotSupported:
                return VZ_ERR_UNSUPPORTED;
            default:
                return VZ_ERR_INTERNAL;
        }
    }
    return fallback_code;
}

void glyph_dispatch_sync_vm(dispatch_queue_t queue, dispatch_block_t block) {
    if (dispatch_get_specific(kGlyphVmQueueKey) == (__bridge void *)queue) {
        block();
    } else {
        dispatch_sync(queue, block);
    }
}

@interface GlyphVmDelegate : NSObject <VZVirtualMachineDelegate>
@property (nonatomic, weak) GlyphVmBox *owner;
@end

@implementation GlyphVmDelegate

- (void)guestDidStopVirtualMachine:(VZVirtualMachine *)virtualMachine {
    (void)virtualMachine;
    GlyphVmBox *box = self.owner;
    if (box == nil || atomic_load(&box->_destroyed)) {
        return;
    }
    glyph_guest_mem_invalidate_box(box);
    if (box->_eventCb != NULL) {
        box->_eventCb(box->_eventUserdata, VZ_VM_EVENT_GUEST_STOPPED, "guest stopped virtual machine");
    }
}

- (void)virtualMachine:(VZVirtualMachine *)virtualMachine didStopWithError:(NSError *)error {
    (void)virtualMachine;
    GlyphVmBox *box = self.owner;
    if (box == nil || atomic_load(&box->_destroyed)) {
        return;
    }
    glyph_guest_mem_invalidate_box(box);
    if (box->_eventCb != NULL) {
        const char *msg = error.localizedDescription.UTF8String;
        box->_eventCb(
            box->_eventUserdata,
            VZ_VM_EVENT_STOPPED_WITH_ERROR,
            msg != NULL ? msg : "virtual machine stopped with error"
        );
    }
}

@end

@implementation GlyphVmBox

- (instancetype)init {
    self = [super init];
    if (self != nil) {
        _vsockLock = OS_UNFAIR_LOCK_INIT;
        _memLock = OS_UNFAIR_LOCK_INIT;
        _nextConnId = 1;
        _nextMappingId = 1;
        _eventCb = NULL;
        _eventUserdata = NULL;
        atomic_init(&_destroyed, false);
        _vsockConnections = [[NSMutableDictionary alloc] init];
        _vsockListeners = [[NSMutableDictionary alloc] init];
        _vsockDelegates = [[NSMutableDictionary alloc] init];
#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
        _guestMappings = [[NSMutableDictionary alloc] init];
#endif
    }
    return self;
}

@end

GlyphVmBox * _Nullable glyph_box_from_handle(VzVmHandle * _Nullable vm) {
    if (vm == NULL || vm->box_retained == NULL) {
        return nil;
    }
    return (__bridge GlyphVmBox *)vm->box_retained;
}

void vz_query_capabilities(VzCapabilities *out_caps) {
    @autoreleasepool {
        if (out_caps == NULL) {
            return;
        }
        memset(out_caps, 0, sizeof(*out_caps));
        out_caps->is_supported = VZVirtualMachine.isSupported ? true : false;
        out_caps->min_cpus = (uint64_t)VZVirtualMachineConfiguration.minimumAllowedCPUCount;
        out_caps->max_cpus = (uint64_t)VZVirtualMachineConfiguration.maximumAllowedCPUCount;
        out_caps->min_memory_bytes = VZVirtualMachineConfiguration.minimumAllowedMemorySize;
        out_caps->max_memory_bytes = VZVirtualMachineConfiguration.maximumAllowedMemorySize;
#ifdef __arm64__
        if (@available(macOS 13.0, *)) {
            switch (VZLinuxRosettaDirectoryShare.availability) {
                case VZLinuxRosettaAvailabilityInstalled:
                    out_caps->rosetta_availability = VZ_ROSETTA_INSTALLED;
                    break;
                case VZLinuxRosettaAvailabilityNotInstalled:
                    out_caps->rosetta_availability = VZ_ROSETTA_NOT_INSTALLED;
                    break;
                default:
                    out_caps->rosetta_availability = VZ_ROSETTA_NOT_SUPPORTED;
                    break;
            }
        }
#else
        out_caps->rosetta_availability = VZ_ROSETTA_NOT_SUPPORTED;
#endif
        if (@available(macOS 15.0, *)) {
            out_caps->nested_virt_supported =
                VZGenericPlatformConfiguration.isNestedVirtualizationSupported ? true : false;
        }
    }
}

int32_t vz_generate_machine_id(uint8_t *out_buf, size_t out_cap, size_t *out_len) {
    @autoreleasepool {
        if (out_buf == NULL || out_len == NULL) {
            return VZ_ERR_INVALID_ARG;
        }
        VZGenericMachineIdentifier *ident = [[VZGenericMachineIdentifier alloc] init];
        NSData *data = ident.dataRepresentation;
        *out_len = data.length;
        if (data.length > out_cap) {
            return VZ_ERR_INVALID_ARG;
        }
        memcpy(out_buf, data.bytes, data.length);
        return VZ_OK;
    }
}

int32_t vz_vm_create_linux(
    const VzLinuxVmConfig *cfg,
    VzVmEventCallback event_cb,
    void *event_userdata,
    bool *out_save_restore_supported,
    VzVmHandle **out_vm,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        if (cfg == NULL || cfg->kernel_path == NULL || out_vm == NULL) {
            glyph_write_err(err_buf, err_cap, @"null argument to vz_vm_create_linux");
            return VZ_ERR_INVALID_ARG;
        }
        *out_vm = NULL;
        if (out_save_restore_supported != NULL) {
            *out_save_restore_supported = false;
        }
        if (!VZVirtualMachine.isSupported) {
            glyph_write_err(err_buf, err_cap, @"Virtualization.framework is not supported on this host");
            return VZ_ERR_UNSUPPORTED;
        }

        GlyphVmBox *box = [[GlyphVmBox alloc] init];
        box->_eventCb = event_cb;
        box->_eventUserdata = event_userdata;

        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL,
            QOS_CLASS_USER_INITIATED,
            0
        );
        dispatch_queue_t vmQueue = dispatch_queue_create("com.glyph3d.appbox.vm", attr);
        dispatch_queue_set_specific(vmQueue, kGlyphVmQueueKey, (__bridge void *)vmQueue, NULL);
        box.vmQueue = vmQueue;

        VZVirtualMachineConfiguration *vzCfg = [[VZVirtualMachineConfiguration alloc] init];
        vzCfg.CPUCount = (NSUInteger)cfg->cpu_count;
        vzCfg.memorySize = cfg->memory_bytes;

        /* Platform + optional persisted generic machine identifier (required for save/restore). */
        VZGenericPlatformConfiguration *platform = [[VZGenericPlatformConfiguration alloc] init];
        if (cfg->machine_id_bytes != NULL && cfg->machine_id_len > 0) {
            NSData *idData = [NSData dataWithBytes:cfg->machine_id_bytes length:cfg->machine_id_len];
            VZGenericMachineIdentifier *ident =
                [[VZGenericMachineIdentifier alloc] initWithDataRepresentation:idData];
            if (ident == nil) {
                glyph_write_err(err_buf, err_cap, @"invalid VZGenericMachineIdentifier dataRepresentation");
                return VZ_ERR_CONFIG;
            }
            platform.machineIdentifier = ident;
        }
        vzCfg.platform = platform;

        /* Linux direct-kernel bootloader */
        NSString *kernelPath = [NSString stringWithUTF8String:cfg->kernel_path];
        VZLinuxBootLoader *boot =
            [[VZLinuxBootLoader alloc] initWithKernelURL:[NSURL fileURLWithPath:kernelPath]];
        if (cfg->cmdline != NULL && cfg->cmdline[0] != '\0') {
            boot.commandLine = [NSString stringWithUTF8String:cfg->cmdline];
        }
        if (cfg->initrd_path != NULL && cfg->initrd_path[0] != '\0') {
            NSString *initrdPath = [NSString stringWithUTF8String:cfg->initrd_path];
            boot.initialRamdiskURL = [NSURL fileURLWithPath:initrdPath];
        }
        vzCfg.bootLoader = boot;

        /* Storage devices (VirtIO-blk) */
        if (cfg->disk_count > 0 && cfg->disks != NULL) {
            NSMutableArray<VZStorageDeviceConfiguration *> *storage =
                [NSMutableArray arrayWithCapacity:cfg->disk_count];
            for (size_t i = 0; i < cfg->disk_count; i++) {
                const VzDiskSpec *d = &cfg->disks[i];
                if (d->path == NULL) {
                    glyph_write_err(err_buf, err_cap, @"disk path is NULL");
                    return VZ_ERR_INVALID_ARG;
                }
                NSURL *diskUrl = [NSURL fileURLWithPath:[NSString stringWithUTF8String:d->path]];
                NSError *diskErr = nil;
                VZDiskImageStorageDeviceAttachment *att =
                    [[VZDiskImageStorageDeviceAttachment alloc] initWithURL:diskUrl
                                                                   readOnly:d->read_only ? YES : NO
                                                                      error:&diskErr];
                if (att == nil) {
                    glyph_write_err(
                        err_buf,
                        err_cap,
                        [NSString stringWithFormat:@"disk %s: %@", d->path, diskErr.localizedDescription]
                    );
                    return glyph_status_from_nserror(diskErr, VZ_ERR_CONFIG);
                }
                VZVirtioBlockDeviceConfiguration *blk =
                    [[VZVirtioBlockDeviceConfiguration alloc] initWithAttachment:att];
                if (d->block_id != NULL && d->block_id[0] != '\0') {
                    NSString *bid = [NSString stringWithUTF8String:d->block_id];
                    NSError *idErr = nil;
                    if (![VZVirtioBlockDeviceConfiguration validateBlockDeviceIdentifier:bid error:&idErr]) {
                        glyph_write_err(err_buf, err_cap, idErr.localizedDescription);
                        return VZ_ERR_CONFIG;
                    }
                    blk.blockDeviceIdentifier = bid;
                }
                [storage addObject:blk];
            }
            vzCfg.storageDevices = storage;
        }

        /* Directory shares (VirtIO-FS + optional Rosetta 2) */
        NSMutableArray<VZDirectorySharingDeviceConfiguration *> *dirDevices = [NSMutableArray array];
        if (cfg->share_count > 0 && cfg->shares != NULL) {
            for (size_t i = 0; i < cfg->share_count; i++) {
                const VzShareSpec *s = &cfg->shares[i];
                if (s->tag == NULL || s->host_path == NULL) {
                    glyph_write_err(err_buf, err_cap, @"share tag or host_path is NULL");
                    return VZ_ERR_INVALID_ARG;
                }
                NSString *tag = [NSString stringWithUTF8String:s->tag];
                NSError *tagErr = nil;
                if (![VZVirtioFileSystemDeviceConfiguration validateTag:tag error:&tagErr]) {
                    glyph_write_err(err_buf, err_cap, tagErr.localizedDescription);
                    return VZ_ERR_CONFIG;
                }
                NSURL *dirUrl = [NSURL fileURLWithPath:[NSString stringWithUTF8String:s->host_path]];
                VZSharedDirectory *shared =
                    [[VZSharedDirectory alloc] initWithURL:dirUrl readOnly:s->read_only ? YES : NO];
                VZSingleDirectoryShare *single =
                    [[VZSingleDirectoryShare alloc] initWithDirectory:shared];
                VZVirtioFileSystemDeviceConfiguration *fsCfg =
                    [[VZVirtioFileSystemDeviceConfiguration alloc] initWithTag:tag];
                fsCfg.share = single;
                [dirDevices addObject:fsCfg];
            }
        }
#ifdef __arm64__
        if (cfg->enable_rosetta) {
            if (@available(macOS 13.0, *)) {
                NSError *rosErr = nil;
                VZLinuxRosettaDirectoryShare *rosShare =
                    [[VZLinuxRosettaDirectoryShare alloc] initWithError:&rosErr];
                if (rosShare == nil) {
                    glyph_write_err(
                        err_buf,
                        err_cap,
                        [NSString stringWithFormat:@"Rosetta unavailable: %@", rosErr.localizedDescription]
                    );
                    return glyph_status_from_nserror(rosErr, VZ_ERR_UNSUPPORTED);
                }
                if (cfg->rosetta_socket_path != NULL && cfg->rosetta_socket_path[0] != '\0') {
                    if (@available(macOS 14.0, *)) {
                        NSError *optErr = nil;
                        NSString *sockPath = [NSString stringWithUTF8String:cfg->rosetta_socket_path];
                        VZLinuxRosettaUnixSocketCachingOptions *opts =
                            [[VZLinuxRosettaUnixSocketCachingOptions alloc] initWithPath:sockPath
                                                                                   error:&optErr];
                        if (opts == nil) {
                            glyph_write_err(err_buf, err_cap, optErr.localizedDescription);
                            return VZ_ERR_CONFIG;
                        }
                        rosShare.options = opts;
                    }
                }
                NSString *tag = (cfg->rosetta_tag != NULL && cfg->rosetta_tag[0] != '\0')
                    ? [NSString stringWithUTF8String:cfg->rosetta_tag]
                    : @"rosetta";
                VZVirtioFileSystemDeviceConfiguration *fsCfg =
                    [[VZVirtioFileSystemDeviceConfiguration alloc] initWithTag:tag];
                fsCfg.share = rosShare;
                [dirDevices addObject:fsCfg];
            }
        }
#endif
        if (dirDevices.count > 0) {
            vzCfg.directorySharingDevices = dirDevices;
        }

        /* VirtIO socket */
        if (cfg->enable_vsock) {
            vzCfg.socketDevices = @[[[VZVirtioSocketDeviceConfiguration alloc] init]];
        }

        /* VirtIO NAT network */
        if (cfg->enable_network_nat) {
            VZVirtioNetworkDeviceConfiguration *net = [[VZVirtioNetworkDeviceConfiguration alloc] init];
            net.attachment = [[VZNATNetworkDeviceAttachment alloc] init];
            if (cfg->mac_address != NULL && cfg->mac_address[0] != '\0') {
                VZMACAddress *mac = [[VZMACAddress alloc]
                    initWithString:[NSString stringWithUTF8String:cfg->mac_address]];
                if (mac == nil) {
                    glyph_write_err(err_buf, err_cap, @"invalid MAC address string");
                    return VZ_ERR_CONFIG;
                }
                net.MACAddress = mac;
            }
            vzCfg.networkDevices = @[net];
        }

        /* VirtIO entropy */
        if (cfg->enable_entropy) {
            vzCfg.entropyDevices = @[[[VZVirtioEntropyDeviceConfiguration alloc] init]];
        }

        /* VirtIO traditional memory balloon */
        if (cfg->enable_balloon) {
            vzCfg.memoryBalloonDevices = @[[[VZVirtioTraditionalMemoryBalloonDeviceConfiguration alloc] init]];
        }

        /* VirtIO audio OUTPUT ONLY (no mic entitlement required) */
        if (cfg->enable_sound_output) {
            VZVirtioSoundDeviceConfiguration *snd = [[VZVirtioSoundDeviceConfiguration alloc] init];
            VZVirtioSoundDeviceOutputStreamConfiguration *outStream =
                [[VZVirtioSoundDeviceOutputStreamConfiguration alloc] init];
            outStream.sink = [[VZHostAudioOutputStreamSink alloc] init];
            snd.streams = @[outStream];
            vzCfg.audioDevices = @[snd];
        }

        /* VirtIO serial console (dup passed FDs so NSFileHandle owns its own copy) */
        if (cfg->serial_read_fd >= 0 || cfg->serial_write_fd >= 0) {
            NSFileHandle *readHandle = nil;
            NSFileHandle *writeHandle = nil;
            if (cfg->serial_read_fd >= 0) {
                int rdup = dup(cfg->serial_read_fd);
                if (rdup < 0) {
                    glyph_write_err(err_buf, err_cap, @"dup(serial_read_fd) failed");
                    return VZ_ERR_INTERNAL;
                }
                readHandle = [[NSFileHandle alloc] initWithFileDescriptor:rdup closeOnDealloc:YES];
            }
            if (cfg->serial_write_fd >= 0) {
                int wdup = dup(cfg->serial_write_fd);
                if (wdup < 0) {
                    glyph_write_err(err_buf, err_cap, @"dup(serial_write_fd) failed");
                    return VZ_ERR_INTERNAL;
                }
                writeHandle = [[NSFileHandle alloc] initWithFileDescriptor:wdup closeOnDealloc:YES];
            }
            VZVirtioConsoleDeviceSerialPortConfiguration *serial =
                [[VZVirtioConsoleDeviceSerialPortConfiguration alloc] init];
            serial.attachment =
                [[VZFileHandleSerialPortAttachment alloc] initWithFileHandleForReading:readHandle
                                                                  fileHandleForWriting:writeHandle];
            vzCfg.serialPorts = @[serial];
        }

        /* Optional macOS 27+ custom VirtIO device (e.g. deviceID=0x0042 for whole-RAM mapping) */
        NSMutableArray<id> *retainedConfigs = [NSMutableArray array];
        if (cfg->enable_custom_virtio) {
            uint16_t devId = cfg->custom_virtio_device_id != 0 ? cfg->custom_virtio_device_id : 0x0042;
            glyph_attach_custom_virtio_config(
                vzCfg,
                box,
                devId,
                cfg->custom_virtio_save_restore ? YES : NO,
                retainedConfigs
            );
        }

#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
        if (cfg->label != NULL && cfg->label[0] != '\0') {
            if (@available(macOS 27.0, *)) {
                vzCfg.label = [NSString stringWithUTF8String:cfg->label];
            }
        }
#endif

        NSError *valErr = nil;
        if (![vzCfg validateWithError:&valErr]) {
            glyph_write_err(
                err_buf,
                err_cap,
                [NSString stringWithFormat:@"VM config validation failed: %@", valErr.localizedDescription]
            );
            return glyph_status_from_nserror(valErr, VZ_ERR_CONFIG);
        }

#ifdef __arm64__
        if (@available(macOS 14.0, *)) {
            NSError *srErr = nil;
            BOOL srOk = [vzCfg validateSaveRestoreSupportWithError:&srErr];
            if (out_save_restore_supported != NULL) {
                *out_save_restore_supported = srOk ? true : false;
            }
        }
#endif

        /* Instantiate VZVirtualMachine off vmQueue (init dispatches didCreateDevice: onto
         * vmQueue/deviceQueue), then attach delegate on vmQueue (SDK invariants #1 & #3). */
        GlyphVmDelegate *vmDelegate = [[GlyphVmDelegate alloc] init];
        vmDelegate.owner = box;
        box.vmDelegate = vmDelegate;

        VZVirtualMachine *machine =
            [[VZVirtualMachine alloc] initWithConfiguration:vzCfg queue:vmQueue];
        glyph_dispatch_sync_vm(vmQueue, ^{
            machine.delegate = vmDelegate;
        });
        (void)retainedConfigs;
        box.vm = machine;

        VzVmHandle *handle = (VzVmHandle *)calloc(1, sizeof(VzVmHandle));
        if (handle == NULL) {
            glyph_write_err(err_buf, err_cap, @"out of memory allocating VzVmHandle");
            return VZ_ERR_INTERNAL;
        }
        handle->box_retained = (void *)CFBridgingRetain(box);
        *out_vm = handle;
        return VZ_OK;
    }
}

static int32_t glyph_run_async_vm_op(
    VzVmHandle *vm,
    void (^op)(VZVirtualMachine *machine, void (^done)(NSError * _Nullable)),
    int32_t fallback_err,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil) {
            glyph_write_err(err_buf, err_cap, @"null VzVmHandle");
            return VZ_ERR_INVALID_ARG;
        }
        if (dispatch_get_specific(kGlyphVmQueueKey) == (__bridge void *)box.vmQueue) {
            glyph_write_err(err_buf, err_cap, @"cannot invoke synchronous VM op from vm.queue");
            return VZ_ERR_STATE;
        }

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block NSError *opErr = nil;
        dispatch_async(box.vmQueue, ^{
            op(box.vm, ^(NSError * _Nullable err) {
                opErr = err;
                dispatch_semaphore_signal(sem);
            });
        });
        dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);

        if (opErr != nil) {
            glyph_write_err(err_buf, err_cap, opErr.localizedDescription);
            return glyph_status_from_nserror(opErr, fallback_err);
        }
        return VZ_OK;
    }
}

int32_t vz_vm_start(VzVmHandle *vm, char *err_buf, size_t err_cap) {
    return glyph_run_async_vm_op(
        vm,
        ^(VZVirtualMachine *machine, void (^done)(NSError * _Nullable)) {
            [machine startWithCompletionHandler:done];
        },
        VZ_ERR_INTERNAL,
        err_buf,
        err_cap
    );
}

int32_t vz_vm_stop(VzVmHandle *vm, char *err_buf, size_t err_cap) {
    GlyphVmBox *box = glyph_box_from_handle(vm);
    if (box != nil) {
        /* SDK invariant #4: deterministically drop VZGuestMemoryMapping before VM stop. */
        glyph_guest_mem_invalidate_box(box);
    }
    return glyph_run_async_vm_op(
        vm,
        ^(VZVirtualMachine *machine, void (^done)(NSError * _Nullable)) {
            [machine stopWithCompletionHandler:done];
        },
        VZ_ERR_STATE,
        err_buf,
        err_cap
    );
}

int32_t vz_vm_request_stop(VzVmHandle *vm, char *err_buf, size_t err_cap) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil) {
            glyph_write_err(err_buf, err_cap, @"null VzVmHandle");
            return VZ_ERR_INVALID_ARG;
        }
        __block BOOL ok = NO;
        __block NSError *err = nil;
        glyph_dispatch_sync_vm(box.vmQueue, ^{
            ok = [box.vm requestStopWithError:&err];
        });
        if (!ok) {
            glyph_write_err(err_buf, err_cap, err.localizedDescription);
            return glyph_status_from_nserror(err, VZ_ERR_STATE);
        }
        return VZ_OK;
    }
}

int32_t vz_vm_pause(VzVmHandle *vm, char *err_buf, size_t err_cap) {
    return glyph_run_async_vm_op(
        vm,
        ^(VZVirtualMachine *machine, void (^done)(NSError * _Nullable)) {
            [machine pauseWithCompletionHandler:done];
        },
        VZ_ERR_STATE,
        err_buf,
        err_cap
    );
}

int32_t vz_vm_resume(VzVmHandle *vm, char *err_buf, size_t err_cap) {
    return glyph_run_async_vm_op(
        vm,
        ^(VZVirtualMachine *machine, void (^done)(NSError * _Nullable)) {
            [machine resumeWithCompletionHandler:done];
        },
        VZ_ERR_STATE,
        err_buf,
        err_cap
    );
}

int32_t vz_vm_save_state(VzVmHandle *vm, const char *path, char *err_buf, size_t err_cap) {
    if (path == NULL) {
        glyph_write_err(err_buf, err_cap, @"null save path");
        return VZ_ERR_INVALID_ARG;
    }
#ifdef __arm64__
    if (@available(macOS 14.0, *)) {
        NSURL *url = [NSURL fileURLWithPath:[NSString stringWithUTF8String:path]];
        return glyph_run_async_vm_op(
            vm,
            ^(VZVirtualMachine *machine, void (^done)(NSError * _Nullable)) {
                [machine saveMachineStateToURL:url completionHandler:done];
            },
            VZ_ERR_SAVE,
            err_buf,
            err_cap
        );
    }
#endif
    glyph_write_err(err_buf, err_cap, @"VM state save requires Apple Silicon macOS 14+");
    return VZ_ERR_UNSUPPORTED;
}

int32_t vz_vm_restore_state(VzVmHandle *vm, const char *path, char *err_buf, size_t err_cap) {
    if (path == NULL) {
        glyph_write_err(err_buf, err_cap, @"null restore path");
        return VZ_ERR_INVALID_ARG;
    }
    GlyphVmBox *box = glyph_box_from_handle(vm);
    if (box != nil) {
        /* SDK invariant #4: clear any guest memory mapping before restore. */
        glyph_guest_mem_invalidate_box(box);
    }
#ifdef __arm64__
    if (@available(macOS 14.0, *)) {
        NSURL *url = [NSURL fileURLWithPath:[NSString stringWithUTF8String:path]];
        return glyph_run_async_vm_op(
            vm,
            ^(VZVirtualMachine *machine, void (^done)(NSError * _Nullable)) {
                [machine restoreMachineStateFromURL:url completionHandler:done];
            },
            VZ_ERR_RESTORE,
            err_buf,
            err_cap
        );
    }
#endif
    glyph_write_err(err_buf, err_cap, @"VM state restore requires Apple Silicon macOS 14+");
    return VZ_ERR_UNSUPPORTED;
}

int32_t vz_vm_state(VzVmHandle *vm) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil) {
            return VZ_STATE_STOPPED;
        }
        __block VZVirtualMachineState st = VZVirtualMachineStateStopped;
        glyph_dispatch_sync_vm(box.vmQueue, ^{
            st = box.vm.state;
        });
        return (int32_t)st;
    }
}

int32_t vz_vm_set_balloon_target(VzVmHandle *vm, uint64_t target_bytes, char *err_buf, size_t err_cap) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil) {
            glyph_write_err(err_buf, err_cap, @"null VzVmHandle");
            return VZ_ERR_INVALID_ARG;
        }
        __block BOOL found = NO;
        glyph_dispatch_sync_vm(box.vmQueue, ^{
            for (VZMemoryBalloonDevice *dev in box.vm.memoryBalloonDevices) {
                if ([dev isKindOfClass:[VZVirtioTraditionalMemoryBalloonDevice class]]) {
                    VZVirtioTraditionalMemoryBalloonDevice *trad =
                        (VZVirtioTraditionalMemoryBalloonDevice *)dev;
                    trad.targetVirtualMachineMemorySize = target_bytes;
                    found = YES;
                    break;
                }
            }
        });
        if (!found) {
            glyph_write_err(err_buf, err_cap, @"no memory balloon device configured");
            return VZ_ERR_UNSUPPORTED;
        }
        return VZ_OK;
    }
}

void vz_vm_destroy(VzVmHandle *vm) {
    @autoreleasepool {
        if (vm == NULL) {
            return;
        }
        GlyphVmBox *box = (GlyphVmBox *)CFBridgingRelease(vm->box_retained);
        vm->box_retained = NULL;
        free(vm);

        if (box == nil) {
            return;
        }
        atomic_store(&box->_destroyed, true);
        glyph_guest_mem_invalidate_box(box);
        glyph_vsock_cleanup_box(box);

        if (dispatch_get_specific(kGlyphVmQueueKey) != (__bridge void *)box.vmQueue) {
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            dispatch_async(box.vmQueue, ^{
                if (box.vm.canStop) {
                    [box.vm stopWithCompletionHandler:^(NSError * _Nullable err) {
                        (void)err;
                        box.vm.delegate = nil;
                        dispatch_semaphore_signal(sem);
                    }];
                } else {
                    box.vm.delegate = nil;
                    dispatch_semaphore_signal(sem);
                }
            });
            dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5LL * NSEC_PER_SEC));
        } else {
            dispatch_async(box.vmQueue, ^{
                if (box.vm.canStop) {
                    [box.vm stopWithCompletionHandler:^(NSError * _Nullable err) {
                        (void)err;
                        box.vm.delegate = nil;
                    }];
                } else {
                    box.vm.delegate = nil;
                }
            });
        }
    }
}
