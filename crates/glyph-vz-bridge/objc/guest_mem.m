#import "vz_internal.h"
#include <string.h>

#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000

@implementation GlyphCustomVirtioDeviceDelegate

- (void)customVirtioDeviceWillStop:(VZCustomVirtioDevice *)device {
    (void)device;
    /* SDK invariant #4: deterministically drop all VZGuestMemoryMapping objects on stop. */
    GlyphVmBox *box = self.owner;
    if (box != nil) {
        glyph_guest_mem_invalidate_box(box);
    }
}

- (void)customVirtioDeviceWillReset:(VZCustomVirtioDevice *)device {
    (void)device;
    /* SDK invariant #4: deterministically drop all VZGuestMemoryMapping objects on reset. */
    GlyphVmBox *box = self.owner;
    if (box != nil) {
        glyph_guest_mem_invalidate_box(box);
    }
}

- (void)customVirtioDeviceWillPause:(VZCustomVirtioDevice *)device {
    (void)device;
}

- (void)customVirtioDeviceWillResume:(VZCustomVirtioDevice *)device {
    (void)device;
}

- (nullable NSData *)customVirtioDeviceSaveStateForRestore:(VZCustomVirtioDevice *)device {
    (void)device;
    /* Stateless stub device for whole-RAM guestMemoryMapping: empty NSData succeeds save. */
    return [NSData data];
}

- (BOOL)customVirtioDeviceShouldRestore:(VZCustomVirtioDevice *)device saveState:(NSData *)saveState {
    (void)device;
    (void)saveState;
    GlyphVmBox *box = self.owner;
    if (box != nil) {
        glyph_guest_mem_invalidate_box(box);
    }
    return YES;
}

@end

@implementation GlyphCustomVirtioConfigDelegate

- (void)customVirtioConfiguration:(VZCustomVirtioDeviceConfiguration *)deviceConfiguration
                  didCreateDevice:(VZCustomVirtioDevice *)device {
    (void)deviceConfiguration;
    /* SDK invariant #3: assign delegate synchronously inside didCreateDevice. */
    device.delegate = self.deviceDelegate;
    GlyphVmBox *box = self.owner;
    if (box != nil) {
        box.customVirtioDevice = device;
    }
}

@end

#endif /* macOS 27.0 SDK */

void glyph_attach_custom_virtio_config(
    VZVirtualMachineConfiguration *vzCfg,
    GlyphVmBox *box,
    uint16_t deviceId,
    BOOL supportsSaveRestore,
    NSMutableArray<id> *outConfigRetain
) {
#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    if (@available(macOS 27.0, *)) {
        GlyphCustomVirtioDeviceDelegate *devDel = [[GlyphCustomVirtioDeviceDelegate alloc] init];
        devDel.owner = box;

        GlyphCustomVirtioConfigDelegate *cfgDel = [[GlyphCustomVirtioConfigDelegate alloc] init];
        cfgDel.owner = box;
        cfgDel.deviceDelegate = devDel;

        /* Retain delegates on box because provider & device hold weak references. */
        box.customDeviceDelegate = devDel;
        box.customConfigDelegate = cfgDel;

        VZCustomVirtioDeviceConfiguration *custom = [[VZCustomVirtioDeviceConfiguration alloc] init];
        custom.deviceID = deviceId;
        custom.PCIClassID = 0xFF; /* Vendor-specific PCI class */
        custom.PCISubclassID = 0x00;
        custom.virtioQueueCount = 1;
        custom.supportsSaveRestore = supportsSaveRestore;
        custom.provider = [[VZCustomVirtioDeviceDelegateProvider alloc] initWithDeviceQueue:box.vmQueue
                                                                                   delegate:cfgDel];
        vzCfg.customVirtioDevices = @[custom];
        [outConfigRetain addObject:custom];
    }
#else
    (void)vzCfg;
    (void)box;
    (void)deviceId;
    (void)supportsSaveRestore;
    (void)outConfigRetain;
#endif
}

void glyph_guest_mem_invalidate_box(GlyphVmBox *box) {
#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    if (box == nil) {
        return;
    }
    os_unfair_lock_lock(&box->_memLock);
    [box.guestMappings removeAllObjects];
    os_unfair_lock_unlock(&box->_memLock);
#else
    (void)box;
#endif
}

bool vz_guest_mem_has_device(VzVmHandle *vm) {
#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil) {
            return false;
        }
        return box.customVirtioDevice != nil;
    }
#else
    (void)vm;
    return false;
#endif
}

int32_t vz_guest_mem_map(
    VzVmHandle *vm,
    uint64_t phys_addr,
    size_t length,
    uint64_t *out_mapping_id,
    size_t *out_mapped_len,
    char *err_buf,
    size_t err_cap
) {
#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    @autoreleasepool {
        if (@available(macOS 27.0, *)) {
            GlyphVmBox *box = glyph_box_from_handle(vm);
            if (box == nil || out_mapping_id == NULL || out_mapped_len == NULL || length == 0) {
                glyph_write_err(err_buf, err_cap, @"invalid arguments to vz_guest_mem_map");
                return VZ_ERR_INVALID_ARG;
            }
            *out_mapping_id = 0;
            *out_mapped_len = 0;

            VZCustomVirtioDevice *dev = (VZCustomVirtioDevice *)box.customVirtioDevice;
            if (dev == nil) {
                glyph_write_err(err_buf, err_cap, @"custom VirtIO device not configured on VM");
                return VZ_ERR_UNSUPPORTED;
            }

            __block uint64_t mid = 0;
            __block size_t mappedLen = 0;
            __block BOOL destroyed = NO;
            glyph_dispatch_sync_vm(dev.deviceQueue, ^{
                if (atomic_load(&box->_destroyed)) {
                    destroyed = YES;
                    return;
                }
                VZGuestMemoryMapping *mapping =
                    [dev guestMemoryMappingAtPhysicalAddress:phys_addr length:length];
                if (mapping == nil || mapping.mutableBytes == NULL) {
                    return;
                }
                os_unfair_lock_lock(&box->_memLock);
                if (!atomic_load(&box->_destroyed)) {
                    mid = box->_nextMappingId++;
                    box.guestMappings[@(mid)] = mapping;
                    mappedLen = (size_t)mapping.length;
                } else {
                    destroyed = YES;
                }
                os_unfair_lock_unlock(&box->_memLock);
            });
            if (destroyed || mid == 0) {
                glyph_write_err(
                    err_buf,
                    err_cap,
                    [NSString stringWithFormat:
                        @"guestMemoryMappingAtPhysicalAddress:0x%llx length:%zu unavailable",
                        (unsigned long long)phys_addr,
                        length]
                );
                return VZ_ERR_STATE;
            }

            *out_mapping_id = mid;
            *out_mapped_len = mappedLen;
            return VZ_OK;
        }
    }
#endif
    (void)vm;
    (void)phys_addr;
    (void)length;
    (void)out_mapping_id;
    (void)out_mapped_len;
    glyph_write_err(err_buf, err_cap, @"VZGuestMemoryMapping requires macOS 27+");
    return VZ_ERR_UNSUPPORTED;
}

int32_t vz_guest_mem_read(
    VzVmHandle *vm,
    uint64_t mapping_id,
    size_t offset,
    uint8_t *dst_buf,
    size_t len,
    char *err_buf,
    size_t err_cap
) {
#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    @autoreleasepool {
        if (@available(macOS 27.0, *)) {
            GlyphVmBox *box = glyph_box_from_handle(vm);
            if (box == nil || mapping_id == 0 || (len > 0 && dst_buf == NULL)) {
                glyph_write_err(err_buf, err_cap, @"invalid arguments to vz_guest_mem_read");
                return VZ_ERR_INVALID_ARG;
            }

            int32_t status = VZ_OK;
            os_unfair_lock_lock(&box->_memLock);
            VZGuestMemoryMapping *mapping = (VZGuestMemoryMapping *)box.guestMappings[@(mapping_id)];
            if (mapping == nil) {
                status = VZ_ERR_STATE;
            } else {
                size_t total = (size_t)mapping.length;
                if (offset > total || len > total - offset) {
                    status = VZ_ERR_INVALID_ARG;
                } else if (len > 0) {
                    const uint8_t *src = (const uint8_t *)mapping.mutableBytes;
                    memcpy(dst_buf, src + offset, len);
                }
            }
            os_unfair_lock_unlock(&box->_memLock);

            if (status == VZ_ERR_STATE) {
                glyph_write_err(err_buf, err_cap, @"guest memory mapping was invalidated or unmapped");
            } else if (status == VZ_ERR_INVALID_ARG) {
                glyph_write_err(err_buf, err_cap, @"guest memory read out of mapping bounds");
            }
            return status;
        }
    }
#endif
    (void)vm;
    (void)mapping_id;
    (void)offset;
    (void)dst_buf;
    (void)len;
    glyph_write_err(err_buf, err_cap, @"VZGuestMemoryMapping requires macOS 27+");
    return VZ_ERR_UNSUPPORTED;
}

void vz_guest_mem_unmap(VzVmHandle *vm, uint64_t mapping_id) {
#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box == nil || mapping_id == 0) {
            return;
        }
        os_unfair_lock_lock(&box->_memLock);
        [box.guestMappings removeObjectForKey:@(mapping_id)];
        os_unfair_lock_unlock(&box->_memLock);
    }
#else
    (void)vm;
    (void)mapping_id;
#endif
}

void vz_guest_mem_invalidate_all(VzVmHandle *vm) {
    @autoreleasepool {
        GlyphVmBox *box = glyph_box_from_handle(vm);
        if (box != nil) {
            glyph_guest_mem_invalidate_box(box);
        }
    }
}
