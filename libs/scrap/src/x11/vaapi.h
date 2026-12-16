#pragma once

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct VaapiX11Capturer VaapiX11Capturer;
typedef struct VaapiVramEncoder VaapiVramEncoder;

typedef void (*VaapiPacketCallback)(const uint8_t *data, int len, int64_t pts,
                                    int key, void *ctx);

/*
 * Return codes for vaapi_x11_cap_frame:
 *   0 = captured frame into *out_surface_id
 *   1 = would block (no damage on this monitor rect)
 *  <0 = error
 */
VaapiX11Capturer *vaapi_x11_cap_create(int16_t x, int16_t y, uint16_t w,
                                       uint16_t h, uint32_t root_hint);
void *vaapi_x11_cap_hw_device(const VaapiX11Capturer *cap);
int vaapi_x11_cap_frame(VaapiX11Capturer *cap, uint32_t *out_surface_id);
void vaapi_x11_cap_destroy(VaapiX11Capturer *cap);

VaapiVramEncoder *vaapi_vram_enc_create(void *hw_dev_ref_ptr,
                                        const char *codec_name, int width,
                                        int height, int kbs, int gop, int fps,
                                        VaapiPacketCallback cb, void *cb_ctx);
int vaapi_vram_enc_encode(VaapiVramEncoder *enc, uint32_t rgb_surface_id,
                          int64_t pts_ms);
int vaapi_vram_enc_encode_repeat(VaapiVramEncoder *enc, int64_t pts_ms);
int vaapi_vram_enc_set_bitrate(VaapiVramEncoder *enc, int kbs);
int vaapi_vram_enc_is_inplace_rc(const VaapiVramEncoder *enc);
void vaapi_vram_enc_destroy(VaapiVramEncoder *enc);

#ifdef __cplusplus
}
#endif
