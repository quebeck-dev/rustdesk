#define _GNU_SOURCE
#include "vaapi.h"

#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <time.h>
#include <unistd.h>

#include <va/va.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>
#include <xcb/xcb.h>
#include <xcb/xproto.h>

#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>

#ifndef VA_SURFACE_ATTRIB_USAGE_HINT_EXPORT
#define VA_SURFACE_ATTRIB_USAGE_HINT_EXPORT 0x00000080
#endif

#ifndef VA_SURFACE_ATTRIB_USAGE_HINT_VPP_READ
#define VA_SURFACE_ATTRIB_USAGE_HINT_VPP_READ 0x00000010
#endif

#define ENCODE_TIMEOUT_MS 1000
#define DAMAGE_REPORT_BOUNDING_BOX 2

typedef struct {
    uint32_t sequence;
} dri3_query_version_cookie_t;

typedef struct {
    uint8_t response_type;
    uint8_t pad0;
    uint16_t sequence;
    uint32_t length;
    uint32_t major_version;
    uint32_t minor_version;
} dri3_query_version_reply_t;

typedef struct {
    uint32_t sequence;
} dri3_open_cookie_t;

typedef struct {
    uint8_t response_type;
    uint8_t nfd;
    uint16_t sequence;
    uint32_t length;
    uint8_t pad0[24];
} dri3_open_reply_t;

typedef struct {
    uint32_t sequence;
} damage_query_version_cookie_t;

typedef struct {
    uint8_t response_type;
    uint8_t pad0;
    uint16_t sequence;
    uint32_t length;
    uint32_t major_version;
    uint32_t minor_version;
} damage_query_version_reply_t;

typedef struct {
    uint8_t response_type;
    uint8_t level;
    uint16_t sequence;
    uint32_t drawable;
    uint32_t damage;
    uint32_t timestamp;
    int16_t x;
    int16_t y;
    uint16_t width;
    uint16_t height;
    int16_t geom_x;
    int16_t geom_y;
    uint16_t geom_w;
    uint16_t geom_h;
} damage_notify_event_t;

typedef dri3_query_version_cookie_t (*fn_dri3_query_version_t)(xcb_connection_t *,
                                                               uint32_t, uint32_t);
typedef dri3_query_version_reply_t *(*fn_dri3_query_version_reply_t)(
    xcb_connection_t *, dri3_query_version_cookie_t, xcb_generic_error_t **);
typedef dri3_open_cookie_t (*fn_dri3_open_t)(xcb_connection_t *, xcb_drawable_t,
                                             uint32_t);
typedef dri3_open_reply_t *(*fn_dri3_open_reply_t)(xcb_connection_t *,
                                                   dri3_open_cookie_t,
                                                   xcb_generic_error_t **);
typedef int *(*fn_dri3_open_reply_fds_t)(xcb_connection_t *,
                                          dri3_open_reply_t *);
typedef xcb_void_cookie_t (*fn_dri3_pixmap_from_buffers_checked_t)(
    xcb_connection_t *, xcb_pixmap_t, xcb_window_t, uint8_t, uint16_t, uint16_t,
    uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t,
    uint32_t, uint8_t, uint8_t, uint64_t, const int32_t *);
typedef xcb_void_cookie_t (*fn_dri3_pixmap_from_buffer_checked_t)(
    xcb_connection_t *, xcb_pixmap_t, xcb_drawable_t, uint32_t, uint16_t,
    uint16_t, uint16_t, uint8_t, uint8_t, int32_t);

typedef damage_query_version_cookie_t (*fn_damage_query_version_t)(
    xcb_connection_t *, uint32_t, uint32_t);
typedef damage_query_version_reply_t *(*fn_damage_query_version_reply_t)(
    xcb_connection_t *, damage_query_version_cookie_t, xcb_generic_error_t **);
typedef xcb_void_cookie_t (*fn_damage_create_checked_t)(xcb_connection_t *,
                                                        uint32_t, xcb_drawable_t,
                                                        uint8_t);
typedef xcb_void_cookie_t (*fn_damage_destroy_t)(xcb_connection_t *, uint32_t);
typedef xcb_void_cookie_t (*fn_damage_subtract_t)(xcb_connection_t *, uint32_t,
                                                  uint32_t, uint32_t);

typedef const char *(*fn_vaQueryVendorString_t)(VADisplay);
typedef const char *(*fn_vaErrorStr_t)(VAStatus);
typedef VAStatus (*fn_vaCreateSurfaces_t)(VADisplay, unsigned int, unsigned int,
                                          unsigned int, VASurfaceID *,
                                          unsigned int, VASurfaceAttrib *,
                                          unsigned int);
typedef VAStatus (*fn_vaDestroySurfaces_t)(VADisplay, VASurfaceID *, int);
typedef VAStatus (*fn_vaExportSurfaceHandle_t)(VADisplay, VASurfaceID, uint32_t,
                                               uint32_t, void *);
typedef VAStatus (*fn_vaCreateConfig_t)(VADisplay, VAProfile, VAEntrypoint,
                                        VAConfigAttrib *, int, VAConfigID *);
typedef VAStatus (*fn_vaDestroyConfig_t)(VADisplay, VAConfigID);
typedef VAStatus (*fn_vaCreateContext_t)(VADisplay, VAConfigID, int, int, int,
                                         VASurfaceID *, int, VAContextID *);
typedef VAStatus (*fn_vaDestroyContext_t)(VADisplay, VAContextID);
typedef VAStatus (*fn_vaCreateBuffer_t)(VADisplay, VAContextID, VABufferType,
                                        unsigned int, unsigned int, void *,
                                        VABufferID *);
typedef VAStatus (*fn_vaDestroyBuffer_t)(VADisplay, VABufferID);
typedef VAStatus (*fn_vaBeginPicture_t)(VADisplay, VAContextID, VASurfaceID);
typedef VAStatus (*fn_vaRenderPicture_t)(VADisplay, VAContextID, VABufferID *,
                                         int);
typedef VAStatus (*fn_vaEndPicture_t)(VADisplay, VAContextID);

typedef struct {
    void *dri3_lib;
    void *damage_lib;
    void *va_lib;

    xcb_extension_t *dri3_id;
    fn_dri3_query_version_t dri3_query_version;
    fn_dri3_query_version_reply_t dri3_query_version_reply;
    fn_dri3_open_t dri3_open;
    fn_dri3_open_reply_t dri3_open_reply;
    fn_dri3_open_reply_fds_t dri3_open_reply_fds;
    fn_dri3_pixmap_from_buffers_checked_t dri3_pixmap_from_buffers_checked;
    fn_dri3_pixmap_from_buffer_checked_t dri3_pixmap_from_buffer_checked;

    xcb_extension_t *damage_id;
    fn_damage_query_version_t damage_query_version;
    fn_damage_query_version_reply_t damage_query_version_reply;
    fn_damage_create_checked_t damage_create_checked;
    fn_damage_destroy_t damage_destroy;
    fn_damage_subtract_t damage_subtract;

    fn_vaQueryVendorString_t vaQueryVendorString;
    fn_vaErrorStr_t vaErrorStr;
    fn_vaCreateSurfaces_t vaCreateSurfaces;
    fn_vaDestroySurfaces_t vaDestroySurfaces;
    fn_vaExportSurfaceHandle_t vaExportSurfaceHandle;
    fn_vaCreateConfig_t vaCreateConfig;
    fn_vaDestroyConfig_t vaDestroyConfig;
    fn_vaCreateContext_t vaCreateContext;
    fn_vaDestroyContext_t vaDestroyContext;
    fn_vaCreateBuffer_t vaCreateBuffer;
    fn_vaDestroyBuffer_t vaDestroyBuffer;
    fn_vaBeginPicture_t vaBeginPicture;
    fn_vaRenderPicture_t vaRenderPicture;
    fn_vaEndPicture_t vaEndPicture;
} VaapiDynSyms;

struct VaapiX11Capturer {
    VaapiDynSyms syms;
    xcb_connection_t *conn;
    xcb_window_t root;
    xcb_pixmap_t pixmap;
    xcb_gcontext_t gc;
    uint32_t damage;
    uint8_t dmg_event_base;
    int has_damage;
    int first_frame;
    int16_t x;
    int16_t y;
    uint16_t w;
    uint16_t h;
    AVBufferRef *hw_dev_ref;
    VADisplay va_dpy;
    VASurfaceID rgb_surf;
};

struct VaapiVramEncoder {
    VaapiDynSyms syms;
    AVBufferRef *hw_dev_ref;
    AVBufferRef *hw_frames_ref;
    AVCodecContext *avctx;
    AVPacket *pkt;
    AVFrame *last_frame;
    int has_last_frame;
    VADisplay va_dpy;
    VAConfigID vpp_cfg;
    VAContextID vpp_ctx;
    int width;
    int height;
    char codec_name[64];
    int gop;
    int fps;
    int kbs;
    VAAPIDynLoadFunctions *orig_funcs_ptr;
    VAAPIDynLoadFunctions orig_funcs;
    VAAPIDynLoadFunctions wrapped_funcs;
    VAContextID enc_va_ctx;
    int opening_avctx;
    int hook_installed;
    int has_rc_template;
    VAEncMiscParameterRateControl rc_template;
    int has_hrd_template;
    VAEncMiscParameterHRD hrd_template;
    int rc_dirty;
    int pending_kbs;
    VaapiPacketCallback cb;
    void *cb_ctx;
};

static int load_va_syms(VaapiDynSyms *s) {
    s->va_lib = dlopen("libva.so.2", RTLD_LAZY | RTLD_LOCAL);
    if (!s->va_lib) return -1;

    s->vaQueryVendorString = (fn_vaQueryVendorString_t)dlsym(s->va_lib, "vaQueryVendorString");
    s->vaErrorStr = (fn_vaErrorStr_t)dlsym(s->va_lib, "vaErrorStr");
    s->vaCreateSurfaces = (fn_vaCreateSurfaces_t)dlsym(s->va_lib, "vaCreateSurfaces");
    s->vaDestroySurfaces = (fn_vaDestroySurfaces_t)dlsym(s->va_lib, "vaDestroySurfaces");
    s->vaExportSurfaceHandle = (fn_vaExportSurfaceHandle_t)dlsym(s->va_lib, "vaExportSurfaceHandle");
    s->vaCreateConfig = (fn_vaCreateConfig_t)dlsym(s->va_lib, "vaCreateConfig");
    s->vaDestroyConfig = (fn_vaDestroyConfig_t)dlsym(s->va_lib, "vaDestroyConfig");
    s->vaCreateContext = (fn_vaCreateContext_t)dlsym(s->va_lib, "vaCreateContext");
    s->vaDestroyContext = (fn_vaDestroyContext_t)dlsym(s->va_lib, "vaDestroyContext");
    s->vaCreateBuffer = (fn_vaCreateBuffer_t)dlsym(s->va_lib, "vaCreateBuffer");
    s->vaDestroyBuffer = (fn_vaDestroyBuffer_t)dlsym(s->va_lib, "vaDestroyBuffer");
    s->vaBeginPicture = (fn_vaBeginPicture_t)dlsym(s->va_lib, "vaBeginPicture");
    s->vaRenderPicture = (fn_vaRenderPicture_t)dlsym(s->va_lib, "vaRenderPicture");
    s->vaEndPicture = (fn_vaEndPicture_t)dlsym(s->va_lib, "vaEndPicture");

    if (!s->vaCreateSurfaces || !s->vaDestroySurfaces || !s->vaExportSurfaceHandle ||
        !s->vaCreateConfig || !s->vaDestroyConfig || !s->vaCreateContext ||
        !s->vaDestroyContext || !s->vaCreateBuffer || !s->vaDestroyBuffer ||
        !s->vaBeginPicture || !s->vaRenderPicture || !s->vaEndPicture) {
        return -1;
    }
    return 0;
}

static int load_x11_syms(VaapiDynSyms *s) {
    s->dri3_lib = dlopen("libxcb-dri3.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!s->dri3_lib) return -1;

    s->dri3_id = (xcb_extension_t *)dlsym(s->dri3_lib, "xcb_dri3_id");
    s->dri3_query_version = (fn_dri3_query_version_t)dlsym(s->dri3_lib, "xcb_dri3_query_version");
    s->dri3_query_version_reply = (fn_dri3_query_version_reply_t)dlsym(s->dri3_lib, "xcb_dri3_query_version_reply");
    s->dri3_open = (fn_dri3_open_t)dlsym(s->dri3_lib, "xcb_dri3_open");
    s->dri3_open_reply = (fn_dri3_open_reply_t)dlsym(s->dri3_lib, "xcb_dri3_open_reply");
    s->dri3_open_reply_fds = (fn_dri3_open_reply_fds_t)dlsym(s->dri3_lib, "xcb_dri3_open_reply_fds");
    s->dri3_pixmap_from_buffers_checked =
        (fn_dri3_pixmap_from_buffers_checked_t)dlsym(s->dri3_lib, "xcb_dri3_pixmap_from_buffers_checked");
    s->dri3_pixmap_from_buffer_checked =
        (fn_dri3_pixmap_from_buffer_checked_t)dlsym(s->dri3_lib, "xcb_dri3_pixmap_from_buffer_checked");

    if (!s->dri3_id || !s->dri3_query_version || !s->dri3_query_version_reply ||
        (!s->dri3_pixmap_from_buffers_checked && !s->dri3_pixmap_from_buffer_checked)) {
        return -1;
    }

    s->damage_lib = dlopen("libxcb-damage.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (s->damage_lib) {
        s->damage_id = (xcb_extension_t *)dlsym(s->damage_lib, "xcb_damage_id");
        s->damage_query_version = (fn_damage_query_version_t)dlsym(s->damage_lib, "xcb_damage_query_version");
        s->damage_query_version_reply = (fn_damage_query_version_reply_t)dlsym(s->damage_lib, "xcb_damage_query_version_reply");
        s->damage_create_checked = (fn_damage_create_checked_t)dlsym(s->damage_lib, "xcb_damage_create_checked");
        s->damage_destroy = (fn_damage_destroy_t)dlsym(s->damage_lib, "xcb_damage_destroy");
        s->damage_subtract = (fn_damage_subtract_t)dlsym(s->damage_lib, "xcb_damage_subtract");
    }
    return 0;
}

static void unload_syms(VaapiDynSyms *s) {
    if (s->dri3_lib) dlclose(s->dri3_lib);
    if (s->damage_lib) dlclose(s->damage_lib);
    if (s->va_lib) dlclose(s->va_lib);
    memset(s, 0, sizeof(*s));
}

static int resolve_render_node_from_dri3(const VaapiDynSyms *s,
                                         xcb_connection_t *conn,
                                         xcb_window_t root, char *out,
                                         size_t out_sz) {
    if (!s->dri3_open || !s->dri3_open_reply || !s->dri3_open_reply_fds) {
        return -1;
    }
    dri3_open_cookie_t ck = s->dri3_open(conn, root, 0);
    xcb_generic_error_t *err = NULL;
    dri3_open_reply_t *rep = s->dri3_open_reply(conn, ck, &err);
    if (err) {
        free(err);
        free(rep);
        return -1;
    }
    if (!rep || rep->nfd < 1) {
        free(rep);
        return -1;
    }
    int *fds = s->dri3_open_reply_fds(conn, rep);
    int fd = fds ? fds[0] : -1;
    free(rep);
    if (fd < 0) return -1;

    struct stat st;
    int rc = -1;
    if (fstat(fd, &st) == 0 && S_ISCHR(st.st_mode)) {
        char sys_drm[128];
        snprintf(sys_drm, sizeof(sys_drm), "/sys/dev/char/%u:%u/device/drm",
                 major(st.st_rdev), minor(st.st_rdev));
        DIR *dir = opendir(sys_drm);
        if (dir) {
            struct dirent *de;
            while ((de = readdir(dir)) != NULL) {
                if (strncmp(de->d_name, "renderD", 7) == 0) {
                    snprintf(out, out_sz, "/dev/dri/%s", de->d_name);
                    rc = 0;
                    break;
                }
            }
            closedir(dir);
        }
    }
    close(fd);
    return rc;
}

VaapiX11Capturer *vaapi_x11_cap_create(int16_t x, int16_t y, uint16_t w,
                                       uint16_t h, uint32_t root_hint) {
    if (w == 0 || h == 0 || (w & 1) || (h & 1)) {
        return NULL;
    }

    VaapiX11Capturer *cap = (VaapiX11Capturer *)calloc(1, sizeof(*cap));
    if (!cap) return NULL;
    cap->rgb_surf = VA_INVALID_SURFACE;
    cap->x = x;
    cap->y = y;
    cap->w = w;
    cap->h = h;
    cap->first_frame = 1;

    if (load_va_syms(&cap->syms) != 0 || load_x11_syms(&cap->syms) != 0) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    int screen_num = 0;
    cap->conn = xcb_connect(NULL, &screen_num);
    if (!cap->conn || xcb_connection_has_error(cap->conn)) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    const xcb_setup_t *setup = xcb_get_setup(cap->conn);
    xcb_screen_iterator_t iter = xcb_setup_roots_iterator(setup);
    xcb_screen_t *chosen = NULL;
    for (int i = 0; iter.rem > 0; i++, xcb_screen_next(&iter)) {
        if (root_hint != 0) {
            if (iter.data->root == root_hint) {
                chosen = iter.data;
                break;
            }
        } else if (i == screen_num) {
            chosen = iter.data;
            break;
        }
    }
    if (!chosen) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }
    cap->root = chosen->root;

    uint8_t depth = chosen->root_depth;
    uint32_t va_fourcc = 0;
    if (depth == 24) {
        va_fourcc = VA_FOURCC_BGRX;
    } else if (depth == 32) {
        va_fourcc = VA_FOURCC_BGRA;
    } else {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    // Verify DRI3 extension version
    const xcb_query_extension_reply_t *dri3_ext =
        xcb_get_extension_data(cap->conn, cap->syms.dri3_id);
    if (!dri3_ext || !dri3_ext->present) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }
    dri3_query_version_reply_t *dri3_ver = cap->syms.dri3_query_version_reply(
        cap->conn, cap->syms.dri3_query_version(cap->conn, 1, 2), NULL);
    if (!dri3_ver) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }
    int has_dri3_12 =
        (dri3_ver->major_version > 1) ||
        (dri3_ver->major_version == 1 && dri3_ver->minor_version >= 2);
    free(dri3_ver);

    char render_node[128] = {0};
    const char *dev_path = NULL;
    if (resolve_render_node_from_dri3(&cap->syms, cap->conn, cap->root,
                                      render_node, sizeof(render_node)) == 0) {
        dev_path = render_node;
    }

    if (av_hwdevice_ctx_create(&cap->hw_dev_ref, AV_HWDEVICE_TYPE_VAAPI,
                               dev_path, NULL, 0) < 0) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }
    AVHWDeviceContext *hw_dev = (AVHWDeviceContext *)cap->hw_dev_ref->data;
    AVVAAPIDeviceContext *va_hwctx = (AVVAAPIDeviceContext *)hw_dev->hwctx;
    cap->va_dpy = va_hwctx->display;
    if (!cap->va_dpy) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    // Require VA-API VPP capability up front before committing to GPU capture.
    VAConfigID test_cfg = VA_INVALID_ID;
    if (cap->syms.vaCreateConfig(cap->va_dpy, VAProfileNone,
                                 VAEntrypointVideoProc, NULL, 0,
                                 &test_cfg) != VA_STATUS_SUCCESS) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }
    cap->syms.vaDestroyConfig(cap->va_dpy, test_cfg);

    VASurfaceAttrib attribs[2];
    memset(attribs, 0, sizeof(attribs));
    attribs[0].type = VASurfaceAttribPixelFormat;
    attribs[0].flags = VA_SURFACE_ATTRIB_SETTABLE;
    attribs[0].value.type = VAGenericValueTypeInteger;
    attribs[0].value.value.i = (int)va_fourcc;
    attribs[1].type = VASurfaceAttribUsageHint;
    attribs[1].flags = VA_SURFACE_ATTRIB_SETTABLE;
    attribs[1].value.type = VAGenericValueTypeInteger;
    attribs[1].value.value.i =
        VA_SURFACE_ATTRIB_USAGE_HINT_VPP_READ | VA_SURFACE_ATTRIB_USAGE_HINT_EXPORT;

    if (cap->syms.vaCreateSurfaces(cap->va_dpy, VA_RT_FORMAT_RGB32, w, h,
                                   &cap->rgb_surf, 1, attribs, 2) != VA_STATUS_SUCCESS) {
        cap->rgb_surf = VA_INVALID_SURFACE;
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    VADRMPRIMESurfaceDescriptor prime;
    memset(&prime, 0, sizeof(prime));
    if (cap->syms.vaExportSurfaceHandle(
            cap->va_dpy, cap->rgb_surf, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
            VA_EXPORT_SURFACE_READ_WRITE | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
            &prime) != VA_STATUS_SUCCESS) {
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    if (prime.num_layers != 1 || prime.num_objects < 1 || prime.num_objects > 4) {
        for (uint32_t i = 0; i < prime.num_objects && i < 4; i++) {
            if (prime.objects[i].fd >= 0) close(prime.objects[i].fd);
        }
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    cap->pixmap = xcb_generate_id(cap->conn);
    xcb_generic_error_t *err = NULL;
    if (has_dri3_12 && cap->syms.dri3_pixmap_from_buffers_checked) {
        int32_t fds[4] = {-1, -1, -1, -1};
        for (uint32_t i = 0; i < prime.num_objects; i++) {
            fds[i] = prime.objects[i].fd;
        }
        xcb_void_cookie_t ck = cap->syms.dri3_pixmap_from_buffers_checked(
            cap->conn, cap->pixmap, cap->root, (uint8_t)prime.num_objects, w, h,
            prime.layers[0].pitch[0], prime.layers[0].offset[0],
            prime.layers[0].pitch[1], prime.layers[0].offset[1],
            prime.layers[0].pitch[2], prime.layers[0].offset[2],
            prime.layers[0].pitch[3], prime.layers[0].offset[3],
            depth, 32, prime.objects[0].drm_format_modifier, fds);
        err = xcb_request_check(cap->conn, ck);
    } else if (prime.num_objects == 1 &&
               prime.objects[0].drm_format_modifier == 0 &&
               cap->syms.dri3_pixmap_from_buffer_checked) {
        xcb_void_cookie_t ck = cap->syms.dri3_pixmap_from_buffer_checked(
            cap->conn, cap->pixmap, cap->root, prime.objects[0].size, w, h,
            (uint16_t)prime.layers[0].pitch[0], depth, 32, prime.objects[0].fd);
        err = xcb_request_check(cap->conn, ck);
    } else {
        for (uint32_t i = 0; i < prime.num_objects; i++) {
            if (prime.objects[i].fd >= 0) close(prime.objects[i].fd);
        }
        cap->pixmap = 0;
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    if (err) {
        free(err);
        cap->pixmap = 0;
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    cap->gc = xcb_generate_id(cap->conn);
    uint32_t gc_vals[2] = {XCB_SUBWINDOW_MODE_INCLUDE_INFERIORS, 0};
    xcb_void_cookie_t gc_ck = xcb_create_gc_checked(
        cap->conn, cap->gc, cap->pixmap,
        XCB_GC_SUBWINDOW_MODE | XCB_GC_GRAPHICS_EXPOSURES, gc_vals);
    err = xcb_request_check(cap->conn, gc_ck);
    if (err) {
        free(err);
        cap->gc = 0;
        vaapi_x11_cap_destroy(cap);
        return NULL;
    }

    // Optional XDamage for idle detection
    if (cap->syms.damage_id && cap->syms.damage_query_version &&
        cap->syms.damage_query_version_reply && cap->syms.damage_create_checked &&
        cap->syms.damage_destroy && cap->syms.damage_subtract) {
        const xcb_query_extension_reply_t *dmg_ext =
            xcb_get_extension_data(cap->conn, cap->syms.damage_id);
        if (dmg_ext && dmg_ext->present) {
            damage_query_version_reply_t *dver =
                cap->syms.damage_query_version_reply(
                    cap->conn, cap->syms.damage_query_version(cap->conn, 1, 1),
                    NULL);
            if (dver) {
                free(dver);
                cap->damage = xcb_generate_id(cap->conn);
                err = xcb_request_check(
                    cap->conn,
                    cap->syms.damage_create_checked(
                        cap->conn, cap->damage, cap->root,
                        DAMAGE_REPORT_BOUNDING_BOX));
                if (!err) {
                    cap->dmg_event_base = dmg_ext->first_event;
                    cap->has_damage = 1;
                } else {
                    free(err);
                    cap->damage = 0;
                }
            }
        }
    }

    return cap;
}

void *vaapi_x11_cap_hw_device(const VaapiX11Capturer *cap) {
    return cap ? (void *)cap->hw_dev_ref : NULL;
}

static int rects_overlap(int32_t ax, int32_t ay, int32_t aw, int32_t ah,
                         int32_t bx, int32_t by, int32_t bw, int32_t bh) {
    return ax < bx + bw && ax + aw > bx && ay < by + bh && ay + ah > by;
}

int vaapi_x11_cap_frame(VaapiX11Capturer *cap, uint32_t *out_surface_id) {
    if (!cap || !out_surface_id || !cap->conn ||
        xcb_connection_has_error(cap->conn)) {
        return -1;
    }

    if (cap->has_damage) {
        int saw_any = 0;
        int saw_rect = 0;
        xcb_generic_event_t *ev = NULL;
        while ((ev = xcb_poll_for_event(cap->conn)) != NULL) {
            if ((ev->response_type & ~0x80) == cap->dmg_event_base) {
                damage_notify_event_t *dev = (damage_notify_event_t *)ev;
                saw_any = 1;
                if (dev->width == 0 || dev->height == 0 ||
                    rects_overlap(dev->x, dev->y, dev->width, dev->height,
                                  cap->x, cap->y, cap->w, cap->h)) {
                    saw_rect = 1;
                }
            }
            free(ev);
        }
        if (saw_any) {
            cap->syms.damage_subtract(cap->conn, cap->damage, 0, 0);
        }
        if (!cap->first_frame && !saw_rect) {
            if (saw_any) {
                xcb_flush(cap->conn);
            }
            return 1; // WouldBlock
        }
    }

    cap->first_frame = 0;
    xcb_void_cookie_t ck = xcb_copy_area_checked(
        cap->conn, cap->root, cap->pixmap, cap->gc, cap->x, cap->y, 0, 0,
        cap->w, cap->h);
    // xcb_request_check synchronizes with the X server (flushing glamor GPU work).
    xcb_generic_error_t *err = xcb_request_check(cap->conn, ck);
    if (err) {
        free(err);
        return -1;
    }

    *out_surface_id = (uint32_t)cap->rgb_surf;
    return 0;
}

void vaapi_x11_cap_destroy(VaapiX11Capturer *cap) {
    if (!cap) return;
    if (cap->conn) {
        if (cap->has_damage && cap->damage && cap->syms.damage_destroy) {
            cap->syms.damage_destroy(cap->conn, cap->damage);
        }
        if (cap->gc) {
            xcb_free_gc(cap->conn, cap->gc);
        }
        if (cap->pixmap) {
            xcb_free_pixmap(cap->conn, cap->pixmap);
        }
        xcb_flush(cap->conn);
        xcb_disconnect(cap->conn);
    }
    if (cap->va_dpy && cap->rgb_surf != VA_INVALID_SURFACE &&
        cap->syms.vaDestroySurfaces) {
        cap->syms.vaDestroySurfaces(cap->va_dpy, &cap->rgb_surf, 1);
    }
    if (cap->hw_dev_ref) {
        av_buffer_unref(&cap->hw_dev_ref);
    }
    unload_syms(&cap->syms);
    free(cap);
}

static int64_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static int do_encode_frame(VaapiVramEncoder *enc, AVFrame *frame,
                           int64_t pts_ms) {
    frame->pts = pts_ms;
    int ret = avcodec_send_frame(enc->avctx, frame);
    if (ret < 0) {
        return ret;
    }

    int encoded = 0;
    int64_t start = now_ms();
    while (now_ms() - start < ENCODE_TIMEOUT_MS) {
        ret = avcodec_receive_packet(enc->avctx, enc->pkt);
        if (ret < 0) {
            break;
        }
        if (enc->pkt->data && enc->pkt->size > 0) {
            encoded = 1;
            enc->cb(enc->pkt->data, enc->pkt->size, enc->pkt->pts,
                    (enc->pkt->flags & AV_PKT_FLAG_KEY) ? 1 : 0, enc->cb_ctx);
        }
        av_packet_unref(enc->pkt);
    }
    av_packet_unref(enc->pkt);
    return encoded ? 0 : -1;
}

#define MAX_VA_ENC_HOOKS 16

static pthread_mutex_t g_va_hook_mu = PTHREAD_MUTEX_INITIALIZER;
static VaapiVramEncoder *g_va_hooks[MAX_VA_ENC_HOOKS];

static void va_hook_register(VaapiVramEncoder *enc) {
    pthread_mutex_lock(&g_va_hook_mu);
    for (int i = 0; i < MAX_VA_ENC_HOOKS; i++) {
        if (g_va_hooks[i] == NULL || g_va_hooks[i] == enc) {
            g_va_hooks[i] = enc;
            break;
        }
    }
    pthread_mutex_unlock(&g_va_hook_mu);
}

static void va_hook_unregister(VaapiVramEncoder *enc) {
    pthread_mutex_lock(&g_va_hook_mu);
    for (int i = 0; i < MAX_VA_ENC_HOOKS; i++) {
        if (g_va_hooks[i] == enc) {
            g_va_hooks[i] = NULL;
        }
    }
    pthread_mutex_unlock(&g_va_hook_mu);
}

static VaapiVramEncoder *va_hook_find(VADisplay dpy) {
    VaapiVramEncoder *found = NULL;
    pthread_mutex_lock(&g_va_hook_mu);
    for (int i = 0; i < MAX_VA_ENC_HOOKS; i++) {
        if (g_va_hooks[i] && g_va_hooks[i]->va_dpy == dpy) {
            found = g_va_hooks[i];
            break;
        }
    }
    pthread_mutex_unlock(&g_va_hook_mu);
    return found;
}

static VAStatus hook_vaCreateContext(VADisplay dpy, VAConfigID config_id,
                                     int picture_width, int picture_height,
                                     int flag, VASurfaceID *render_targets,
                                     int num_render_targets,
                                     VAContextID *context) {
    VaapiVramEncoder *enc = va_hook_find(dpy);
    if (!enc || !enc->orig_funcs.vaCreateContext) {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    }
    VAStatus st = enc->orig_funcs.vaCreateContext(
        dpy, config_id, picture_width, picture_height, flag, render_targets,
        num_render_targets, context);
    if (st == VA_STATUS_SUCCESS && context && enc->opening_avctx) {
        enc->enc_va_ctx = *context;
        enc->has_rc_template = 0;
        enc->has_hrd_template = 0;
        enc->rc_dirty = 0;
    }
    return st;
}

static VAStatus hook_vaCreateBuffer(VADisplay dpy, VAContextID context,
                                    VABufferType type, unsigned int size,
                                    unsigned int num_elements, void *data,
                                    VABufferID *buf_id) {
    VaapiVramEncoder *enc = va_hook_find(dpy);
    if (!enc || !enc->orig_funcs.vaCreateBuffer) {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    }
    if (context == enc->enc_va_ctx && type == VAEncMiscParameterBufferType &&
        data != NULL && num_elements >= 1) {
        const VAEncMiscParameterBuffer *misc =
            (const VAEncMiscParameterBuffer *)data;
        if (misc->type == VAEncMiscParameterTypeRateControl &&
            size >= sizeof(VAEncMiscParameterBuffer) +
                        sizeof(VAEncMiscParameterRateControl)) {
            memcpy(&enc->rc_template, misc->data, sizeof(enc->rc_template));
            enc->has_rc_template = 1;
        } else if (misc->type == VAEncMiscParameterTypeHRD &&
                   size >= sizeof(VAEncMiscParameterBuffer) +
                               sizeof(VAEncMiscParameterHRD)) {
            memcpy(&enc->hrd_template, misc->data, sizeof(enc->hrd_template));
            enc->has_hrd_template = 1;
        }
    }
    return enc->orig_funcs.vaCreateBuffer(dpy, context, type, size,
                                          num_elements, data, buf_id);
}

static VAStatus hook_vaEndPicture(VADisplay dpy, VAContextID context) {
    VaapiVramEncoder *enc = va_hook_find(dpy);
    if (!enc || !enc->orig_funcs.vaEndPicture) {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    }
    VABufferID rc_buf = VA_INVALID_ID;
    VABufferID hrd_buf = VA_INVALID_ID;
    if (context == enc->enc_va_ctx && enc->rc_dirty && enc->has_rc_template &&
        enc->orig_funcs.vaCreateBuffer && enc->orig_funcs.vaRenderPicture) {
        int64_t target_bps = (int64_t)enc->pending_kbs * 1000;
        int64_t max_bps = (target_bps * 11) / 10;
        if (max_bps < target_bps) max_bps = target_bps;
        if (max_bps > UINT32_MAX) max_bps = UINT32_MAX;

        unsigned char rc_raw[sizeof(VAEncMiscParameterBuffer) +
                             sizeof(VAEncMiscParameterRateControl)];
        memset(rc_raw, 0, sizeof(rc_raw));
        VAEncMiscParameterBuffer *rc_hdr = (VAEncMiscParameterBuffer *)rc_raw;
        rc_hdr->type = VAEncMiscParameterTypeRateControl;
        VAEncMiscParameterRateControl rc = enc->rc_template;
        rc.bits_per_second = (uint32_t)max_bps;
        rc.target_percentage = 91;
        rc.rc_flags.bits.reset = 1;
        memcpy(rc_hdr->data, &rc, sizeof(rc));

        if (enc->orig_funcs.vaCreateBuffer(dpy, context,
                                           VAEncMiscParameterBufferType,
                                           (unsigned int)sizeof(rc_raw), 1,
                                           rc_raw, &rc_buf) ==
            VA_STATUS_SUCCESS) {
            (void)enc->orig_funcs.vaRenderPicture(dpy, context, &rc_buf, 1);
        }

        if (enc->has_hrd_template) {
            int64_t buf_bits = target_bps;
            if (buf_bits < 256000) buf_bits = 256000;
            if (buf_bits > INT_MAX) buf_bits = INT_MAX;

            unsigned char hrd_raw[sizeof(VAEncMiscParameterBuffer) +
                                  sizeof(VAEncMiscParameterHRD)];
            memset(hrd_raw, 0, sizeof(hrd_raw));
            VAEncMiscParameterBuffer *hrd_hdr =
                (VAEncMiscParameterBuffer *)hrd_raw;
            hrd_hdr->type = VAEncMiscParameterTypeHRD;
            VAEncMiscParameterHRD hrd = enc->hrd_template;
            hrd.buffer_size = (uint32_t)buf_bits;
            hrd.initial_buffer_fullness = (uint32_t)(buf_bits / 2);
            memcpy(hrd_hdr->data, &hrd, sizeof(hrd));

            if (enc->orig_funcs.vaCreateBuffer(dpy, context,
                                               VAEncMiscParameterBufferType,
                                               (unsigned int)sizeof(hrd_raw), 1,
                                               hrd_raw, &hrd_buf) ==
                VA_STATUS_SUCCESS) {
                (void)enc->orig_funcs.vaRenderPicture(dpy, context, &hrd_buf,
                                                      1);
            }
        }
        enc->rc_dirty = 0;
    }

    VAStatus st = enc->orig_funcs.vaEndPicture(dpy, context);
    if (enc->orig_funcs.vaDestroyBuffer) {
        if (rc_buf != VA_INVALID_ID) {
            (void)enc->orig_funcs.vaDestroyBuffer(dpy, rc_buf);
        }
        if (hrd_buf != VA_INVALID_ID) {
            (void)enc->orig_funcs.vaDestroyBuffer(dpy, hrd_buf);
        }
    }
    return st;
}

static VAStatus hook_vaDestroyContext(VADisplay dpy, VAContextID context) {
    VaapiVramEncoder *enc = va_hook_find(dpy);
    if (!enc || !enc->orig_funcs.vaDestroyContext) {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    }
    if (context == enc->enc_va_ctx) {
        enc->enc_va_ctx = VA_INVALID_ID;
        enc->has_rc_template = 0;
        enc->has_hrd_template = 0;
        enc->rc_dirty = 0;
    }
    return enc->orig_funcs.vaDestroyContext(dpy, context);
}

static AVCodecContext *open_vaapi_avctx(VaapiVramEncoder *enc, int kbs) {
    const AVCodec *codec = avcodec_find_encoder_by_name(enc->codec_name);
    if (!codec) return NULL;

    AVCodecContext *c = avcodec_alloc_context3(codec);
    if (!c) return NULL;

    c->width = enc->width;
    c->height = enc->height;
    c->pix_fmt = AV_PIX_FMT_VAAPI;
    c->sw_pix_fmt = AV_PIX_FMT_NV12;
    c->hw_frames_ctx = av_buffer_ref(enc->hw_frames_ref);
    c->has_b_frames = 0;
    c->max_b_frames = 0;
    c->gop_size = (enc->gop > 0 && enc->gop < INT16_MAX) ? enc->gop : INT16_MAX;
    c->keyint_min = INT_MAX;
    if (kbs > 0) {
        int64_t target_bps = (int64_t)kbs * 1000;
        int64_t max_bps = (target_bps * 11) / 10;
        if (max_bps < target_bps) max_bps = target_bps;
        int64_t buf_bits = target_bps;
        if (buf_bits < 256000) buf_bits = 256000;
        if (buf_bits > INT_MAX) buf_bits = INT_MAX;
        c->bit_rate = target_bps;
        c->rc_max_rate = max_bps;
        c->rc_buffer_size = (int)buf_bits;
        c->rc_initial_buffer_occupancy = c->rc_buffer_size / 2;
    }
    c->time_base = av_make_q(1, 1000);
    c->framerate = av_make_q(enc->fps > 0 ? enc->fps : 30, 1);
    c->flags |= AV_CODEC_FLAG2_LOCAL_HEADER | AV_CODEC_FLAG_LOW_DELAY;
    c->slices = 1;
    c->thread_type = FF_THREAD_SLICE;
    c->thread_count = 1;
    c->color_range = AVCOL_RANGE_MPEG;
    c->colorspace = AVCOL_SPC_SMPTE170M;
    c->color_primaries = AVCOL_PRI_SMPTE170M;
    c->color_trc = AVCOL_TRC_SMPTE170M;
    if (strstr(enc->codec_name, "h264") != NULL) {
        c->profile = FF_PROFILE_H264_HIGH;
    } else if (strstr(enc->codec_name, "hevc") != NULL) {
        c->profile = FF_PROFILE_HEVC_MAIN;
    }

    if (av_opt_set(c->priv_data, "async_depth", "1", 0) < 0) {
        avcodec_free_context(&c);
        return NULL;
    }
    (void)av_opt_set_int(c->priv_data, "idr_interval", INT_MAX, 0);
    (void)av_opt_set(c->priv_data, "rc_mode", "VBR", 0);
    enc->opening_avctx = 1;
    int open_rc = avcodec_open2(c, codec, NULL);
    enc->opening_avctx = 0;
    if (open_rc < 0) {
        avcodec_free_context(&c);
        return NULL;
    }
    return c;
}

VaapiVramEncoder *vaapi_vram_enc_create(void *hw_dev_ref_ptr,
                                        const char *codec_name, int width,
                                        int height, int kbs, int gop, int fps,
                                        VaapiPacketCallback cb, void *cb_ctx) {
    if (!hw_dev_ref_ptr || !codec_name || !cb || width <= 0 || height <= 0 ||
        (width & 1) || (height & 1) ||
        strlen(codec_name) >= sizeof(((VaapiVramEncoder *)0)->codec_name)) {
        return NULL;
    }

    VaapiVramEncoder *enc = (VaapiVramEncoder *)calloc(1, sizeof(*enc));
    if (!enc) return NULL;
    enc->vpp_cfg = VA_INVALID_ID;
    enc->vpp_ctx = VA_INVALID_ID;
    enc->enc_va_ctx = VA_INVALID_ID;
    enc->width = width;
    enc->height = height;
    snprintf(enc->codec_name, sizeof(enc->codec_name), "%s", codec_name);
    enc->gop = gop;
    enc->fps = fps;
    enc->kbs = kbs;
    enc->cb = cb;
    enc->cb_ctx = cb_ctx;

    if (load_va_syms(&enc->syms) != 0) {
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }

    enc->hw_dev_ref = av_buffer_ref((AVBufferRef *)hw_dev_ref_ptr);
    if (!enc->hw_dev_ref) {
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }
    AVHWDeviceContext *hw_dev = (AVHWDeviceContext *)enc->hw_dev_ref->data;
    AVVAAPIDeviceContext *va_hwctx = (AVVAAPIDeviceContext *)hw_dev->hwctx;
    enc->va_dpy = va_hwctx->display;
    if (!enc->va_dpy) {
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }

    if (va_hwctx->funcs && va_hwctx->funcs->vaCreateContext &&
        va_hwctx->funcs->vaCreateBuffer && va_hwctx->funcs->vaRenderPicture &&
        va_hwctx->funcs->vaEndPicture && va_hwctx->funcs->vaDestroyContext) {
        enc->orig_funcs_ptr = va_hwctx->funcs;
        enc->orig_funcs = *va_hwctx->funcs;
        enc->wrapped_funcs = enc->orig_funcs;
        enc->wrapped_funcs.vaCreateContext = hook_vaCreateContext;
        enc->wrapped_funcs.vaCreateBuffer = hook_vaCreateBuffer;
        enc->wrapped_funcs.vaEndPicture = hook_vaEndPicture;
        enc->wrapped_funcs.vaDestroyContext = hook_vaDestroyContext;
        va_hook_register(enc);
        va_hwctx->funcs = &enc->wrapped_funcs;
        enc->hook_installed = 1;
    }

    enc->hw_frames_ref = av_hwframe_ctx_alloc(enc->hw_dev_ref);
    if (!enc->hw_frames_ref) {
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }
    AVHWFramesContext *fctx = (AVHWFramesContext *)enc->hw_frames_ref->data;
    fctx->format = AV_PIX_FMT_VAAPI;
    fctx->sw_format = AV_PIX_FMT_NV12;
    fctx->width = width;
    fctx->height = height;
    fctx->initial_pool_size = 4;
    if (av_hwframe_ctx_init(enc->hw_frames_ref) < 0) {
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }

    enc->avctx = open_vaapi_avctx(enc, kbs);
    if (!enc->avctx) {
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }

    if (enc->syms.vaCreateConfig(enc->va_dpy, VAProfileNone,
                                 VAEntrypointVideoProc, NULL, 0,
                                 &enc->vpp_cfg) != VA_STATUS_SUCCESS) {
        enc->vpp_cfg = VA_INVALID_ID;
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }
    if (enc->syms.vaCreateContext(enc->va_dpy, enc->vpp_cfg, width, height,
                                  VA_PROGRESSIVE, NULL, 0,
                                  &enc->vpp_ctx) != VA_STATUS_SUCCESS) {
        enc->vpp_ctx = VA_INVALID_ID;
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }

    enc->pkt = av_packet_alloc();
    enc->last_frame = av_frame_alloc();
    if (!enc->pkt || !enc->last_frame) {
        vaapi_vram_enc_destroy(enc);
        return NULL;
    }

    return enc;
}

int vaapi_vram_enc_encode(VaapiVramEncoder *enc, uint32_t rgb_surface_id,
                          int64_t pts_ms) {
    if (!enc || rgb_surface_id == VA_INVALID_SURFACE) return -1;

    AVFrame *nv12 = av_frame_alloc();
    if (!nv12) return -1;
    if (av_hwframe_get_buffer(enc->hw_frames_ref, nv12, 0) < 0) {
        av_frame_free(&nv12);
        return -1;
    }

    VASurfaceID nv12_surf = (VASurfaceID)(uintptr_t)nv12->data[3];
    VAProcPipelineParameterBuffer vpp_param;
    memset(&vpp_param, 0, sizeof(vpp_param));
    VARectangle src_rect = {0, 0, (uint16_t)enc->width, (uint16_t)enc->height};
    VARectangle dst_rect = {0, 0, (uint16_t)enc->width, (uint16_t)enc->height};
    vpp_param.surface = (VASurfaceID)rgb_surface_id;
    vpp_param.surface_region = &src_rect;
    vpp_param.output_region = &dst_rect;
    vpp_param.output_color_standard = VAProcColorStandardBT601;

    VABufferID vpp_buf = VA_INVALID_ID;
    VAStatus st = enc->syms.vaCreateBuffer(
        enc->va_dpy, enc->vpp_ctx, VAProcPipelineParameterBufferType,
        sizeof(vpp_param), 1, &vpp_param, &vpp_buf);
    if (st != VA_STATUS_SUCCESS) {
        av_frame_free(&nv12);
        return -1;
    }

    st = enc->syms.vaBeginPicture(enc->va_dpy, enc->vpp_ctx, nv12_surf);
    if (st == VA_STATUS_SUCCESS) {
        st = enc->syms.vaRenderPicture(enc->va_dpy, enc->vpp_ctx, &vpp_buf, 1);
    }
    if (st == VA_STATUS_SUCCESS) {
        st = enc->syms.vaEndPicture(enc->va_dpy, enc->vpp_ctx);
    }
    enc->syms.vaDestroyBuffer(enc->va_dpy, vpp_buf);
    if (st != VA_STATUS_SUCCESS) {
        av_frame_free(&nv12);
        return -1;
    }

    av_frame_unref(enc->last_frame);
    if (av_frame_ref(enc->last_frame, nv12) == 0) {
        enc->has_last_frame = 1;
    } else {
        enc->has_last_frame = 0;
    }

    int rc = do_encode_frame(enc, nv12, pts_ms);
    av_frame_free(&nv12);
    return rc;
}

int vaapi_vram_enc_encode_repeat(VaapiVramEncoder *enc, int64_t pts_ms) {
    if (!enc || !enc->has_last_frame) return -1;

    AVFrame *tmp = av_frame_alloc();
    if (!tmp) return -1;
    if (av_frame_ref(tmp, enc->last_frame) < 0) {
        av_frame_free(&tmp);
        return -1;
    }
    int rc = do_encode_frame(enc, tmp, pts_ms);
    av_frame_free(&tmp);
    return rc;
}

int vaapi_vram_enc_is_inplace_rc(const VaapiVramEncoder *enc) {
    return (enc && enc->hook_installed && enc->enc_va_ctx != VA_INVALID_ID &&
            enc->has_rc_template)
               ? 1
               : 0;
}

int vaapi_vram_enc_set_bitrate(VaapiVramEncoder *enc, int kbs) {
    if (!enc || kbs <= 0) return -1;
    if (kbs == enc->kbs) return 0;

    if (vaapi_vram_enc_is_inplace_rc(enc)) {
        enc->pending_kbs = kbs;
        enc->rc_dirty = 1;
        enc->kbs = kbs;
        return 0;
    }

    AVCodecContext *next = open_vaapi_avctx(enc, kbs);
    if (!next) return -1;

    if (enc->avctx) {
        avcodec_free_context(&enc->avctx);
    }
    enc->avctx = next;
    enc->kbs = kbs;
    return 0;
}

void vaapi_vram_enc_destroy(VaapiVramEncoder *enc) {
    if (!enc) return;
    if (enc->last_frame) av_frame_free(&enc->last_frame);
    if (enc->pkt) av_packet_free(&enc->pkt);
    if (enc->avctx) avcodec_free_context(&enc->avctx);
    if (enc->hook_installed && enc->hw_dev_ref) {
        AVHWDeviceContext *hw_dev = (AVHWDeviceContext *)enc->hw_dev_ref->data;
        AVVAAPIDeviceContext *va_hwctx = (AVVAAPIDeviceContext *)hw_dev->hwctx;
        if (va_hwctx->funcs == &enc->wrapped_funcs) {
            va_hwctx->funcs = enc->orig_funcs_ptr;
        }
        va_hook_unregister(enc);
        enc->hook_installed = 0;
    }
    if (enc->hw_frames_ref) av_buffer_unref(&enc->hw_frames_ref);
    if (enc->va_dpy) {
        if (enc->vpp_ctx != VA_INVALID_ID && enc->syms.vaDestroyContext) {
            enc->syms.vaDestroyContext(enc->va_dpy, enc->vpp_ctx);
        }
        if (enc->vpp_cfg != VA_INVALID_ID && enc->syms.vaDestroyConfig) {
            enc->syms.vaDestroyConfig(enc->va_dpy, enc->vpp_cfg);
        }
    }
    if (enc->hw_dev_ref) av_buffer_unref(&enc->hw_dev_ref);
    unload_syms(&enc->syms);
    free(enc);
}
