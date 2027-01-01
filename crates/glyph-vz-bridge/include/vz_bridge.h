#ifndef GLYPH_VZ_BRIDGE_H
#define GLYPH_VZ_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct VzVmHandle VzVmHandle;
typedef struct VzPowerHandle VzPowerHandle;

typedef enum VzStatus {
    VZ_OK = 0,
    VZ_ERR_INVALID_ARG = 1,
    VZ_ERR_UNSUPPORTED = 2,
    VZ_ERR_CONFIG = 3,
    VZ_ERR_STATE = 4,
    VZ_ERR_SAVE = 5,
    VZ_ERR_RESTORE = 6,
    VZ_ERR_INTERNAL = 7,
} VzStatus;

typedef enum VzVmState {
    VZ_STATE_STOPPED = 0,
    VZ_STATE_RUNNING = 1,
    VZ_STATE_PAUSED = 2,
    VZ_STATE_ERROR = 3,
    VZ_STATE_STARTING = 4,
    VZ_STATE_PAUSING = 5,
    VZ_STATE_RESUMING = 6,
    VZ_STATE_STOPPING = 7,
    VZ_STATE_SAVING = 8,
    VZ_STATE_RESTORING = 9,
} VzVmState;

typedef enum VzRosettaAvailability {
    VZ_ROSETTA_NOT_SUPPORTED = 0,
    VZ_ROSETTA_NOT_INSTALLED = 1,
    VZ_ROSETTA_INSTALLED = 2,
} VzRosettaAvailability;

typedef enum VzVmEventKind {
    VZ_VM_EVENT_GUEST_STOPPED = 1,
    VZ_VM_EVENT_STOPPED_WITH_ERROR = 2,
} VzVmEventKind;

typedef enum VzPowerEventKind {
    VZ_POWER_WILL_SLEEP = 1,
    VZ_POWER_DID_WAKE = 2,
    VZ_POWER_MEM_WARN = 3,
    VZ_POWER_MEM_CRITICAL = 4,
} VzPowerEventKind;

typedef struct VzCapabilities {
    bool is_supported;
    uint64_t min_cpus;
    uint64_t max_cpus;
    uint64_t min_memory_bytes;
    uint64_t max_memory_bytes;
    int32_t rosetta_availability;
    bool nested_virt_supported;
} VzCapabilities;

typedef struct VzDiskSpec {
    const char *path;
    bool read_only;
    const char *block_id;
} VzDiskSpec;

typedef struct VzShareSpec {
    const char *tag;
    const char *host_path;
    bool read_only;
} VzShareSpec;

typedef struct VzLinuxVmConfig {
    const char *kernel_path;
    const char *initrd_path;
    const char *cmdline;
    uint64_t cpu_count;
    uint64_t memory_bytes;
    const uint8_t *machine_id_bytes;
    size_t machine_id_len;
    const VzDiskSpec *disks;
    size_t disk_count;
    const VzShareSpec *shares;
    size_t share_count;
    bool enable_rosetta;
    const char *rosetta_tag;
    const char *rosetta_socket_path;
    bool enable_vsock;
    bool enable_network_nat;
    const char *mac_address;
    bool enable_entropy;
    bool enable_balloon;
    bool enable_sound_output;
    int32_t serial_read_fd;
    int32_t serial_write_fd;
    bool enable_custom_virtio;
    uint16_t custom_virtio_device_id;
    bool custom_virtio_save_restore;
    const char *label;
} VzLinuxVmConfig;

typedef void (*VzVmEventCallback)(void *userdata, int32_t event_kind, const char *message);
typedef void (*VzVsockAcceptCallback)(void *userdata, uint32_t port, uint64_t conn_id, int32_t fd);
typedef void (*VzPowerEventCallback)(void *userdata, int32_t event_kind, uint64_t token);

/* Capabilities & identifiers */
void vz_query_capabilities(VzCapabilities *out_caps);
int32_t vz_generate_machine_id(uint8_t *out_buf, size_t out_cap, size_t *out_len);

/* VM lifecycle */
int32_t vz_vm_create_linux(
    const VzLinuxVmConfig *cfg,
    VzVmEventCallback event_cb,
    void *event_userdata,
    bool *out_save_restore_supported,
    VzVmHandle **out_vm,
    char *err_buf,
    size_t err_cap
);
int32_t vz_vm_start(VzVmHandle *vm, char *err_buf, size_t err_cap);
int32_t vz_vm_stop(VzVmHandle *vm, char *err_buf, size_t err_cap);
int32_t vz_vm_request_stop(VzVmHandle *vm, char *err_buf, size_t err_cap);
int32_t vz_vm_pause(VzVmHandle *vm, char *err_buf, size_t err_cap);
int32_t vz_vm_resume(VzVmHandle *vm, char *err_buf, size_t err_cap);
int32_t vz_vm_save_state(VzVmHandle *vm, const char *path, char *err_buf, size_t err_cap);
int32_t vz_vm_restore_state(VzVmHandle *vm, const char *path, char *err_buf, size_t err_cap);
int32_t vz_vm_state(VzVmHandle *vm);
int32_t vz_vm_set_balloon_target(VzVmHandle *vm, uint64_t target_bytes, char *err_buf, size_t err_cap);
void vz_vm_destroy(VzVmHandle *vm);

/* VirtIO socket (vsock) */
int32_t vz_vsock_connect(
    VzVmHandle *vm,
    uint32_t port,
    uint64_t *out_conn_id,
    int32_t *out_fd,
    char *err_buf,
    size_t err_cap
);
int32_t vz_vsock_listen(
    VzVmHandle *vm,
    uint32_t port,
    VzVsockAcceptCallback accept_cb,
    void *accept_userdata,
    char *err_buf,
    size_t err_cap
);
int32_t vz_vsock_unlisten(VzVmHandle *vm, uint32_t port, char *err_buf, size_t err_cap);
void vz_vsock_close(VzVmHandle *vm, uint64_t conn_id);

/* Custom VirtIO device & guest RAM mapping */
bool vz_guest_mem_has_device(VzVmHandle *vm);
int32_t vz_guest_mem_map(
    VzVmHandle *vm,
    uint64_t phys_addr,
    size_t length,
    uint64_t *out_mapping_id,
    size_t *out_mapped_len,
    char *err_buf,
    size_t err_cap
);
int32_t vz_guest_mem_read(
    VzVmHandle *vm,
    uint64_t mapping_id,
    size_t offset,
    uint8_t *dst_buf,
    size_t len,
    char *err_buf,
    size_t err_cap
);
void vz_guest_mem_unmap(VzVmHandle *vm, uint64_t mapping_id);
void vz_guest_mem_invalidate_all(VzVmHandle *vm);

/* IOKit headless sleep/wake + memory pressure monitor */
int32_t vz_power_create(
    VzPowerEventCallback cb,
    void *userdata,
    VzPowerHandle **out_power,
    char *err_buf,
    size_t err_cap
);
void vz_power_allow_sleep(VzPowerHandle *power, uint64_t token);
void vz_power_destroy(VzPowerHandle *power);

#ifdef __cplusplus
}
#endif

#endif /* GLYPH_VZ_BRIDGE_H */
