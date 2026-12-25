// The graphics of the fake OBS for the source "Tapline Video": real textures on a real device, and what is
// drawn is read back.
extern "C" {
#include <obs-module.h>
#include <graphics/graphics.h>
#include <util/platform.h>
}
#include "gfx.h"
#include <d3d11.h>
#include <wrl/client.h>
#include <vector>

using Microsoft::WRL::ComPtr;

struct gs_texture {
    ComPtr<ID3D11Texture2D> texture;
    uint32_t width, height;
};

static ComPtr<ID3D11Device> device;
static ComPtr<ID3D11DeviceContext> context;
static bool isOnCard;
static uint64_t frameTime;
static std::vector<uint32_t> dots;
static uint32_t dotsWide, dotsHigh;
static float moveX, moveY, scaleNow = 1;
static bool isDrawn;

extern "C" {
int gfx_start(int on_card)
{
    isOnCard = on_card != 0;
    for (const auto kind : { D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP })
        if (SUCCEEDED(D3D11CreateDevice(nullptr, kind, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &context)))
            return 1;
    return 0;
}
void gfx_frame(uint64_t time)
{
    frameTime = time;
    isDrawn = false;
}
int gfx_take(const uint32_t** out, uint32_t* width, uint32_t* height, float* x, float* y, float* scale)
{
    *out = dots.data();
    *width = dotsWide;
    *height = dotsHigh;
    *x = moveX;
    *y = moveY;
    *scale = scaleNow;
    return isDrawn;
}
uint64_t obs_get_video_frame_time(void) { return frameTime; }
int gs_get_device_type(void) { return isOnCard ? GS_DEVICE_DIRECT3D_11 : GS_DEVICE_OPENGL; }
void* gs_get_device_obj(void) { return device.Get(); }
void* gs_texture_get_obj(gs_texture_t* tex) { return tex->texture.Get(); }
gs_texture_t* gs_texture_create(uint32_t width, uint32_t height, enum gs_color_format, uint32_t, const uint8_t**, uint32_t)
{
    D3D11_TEXTURE2D_DESC d{ width, height, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, { 1, 0 }, D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE, 0, 0 };
    auto* t = new gs_texture{ nullptr, width, height };
    device->CreateTexture2D(&d, nullptr, &t->texture);
    return t;
}
void gs_texture_destroy(gs_texture_t* tex) { delete tex; }
void gs_texture_set_image(gs_texture_t* tex, const uint8_t* data, uint32_t linesize, bool)
{
    context->UpdateSubresource(tex->texture.Get(), 0, nullptr, data, linesize, 0);
}
void gs_matrix_push(void) {}
void gs_matrix_pop(void) {}
void gs_matrix_translate3f(float x, float y, float) { moveX = x, moveY = y; }
void gs_matrix_scale3f(float x, float, float) { scaleNow = x; }
void gs_draw_sprite(gs_texture_t* tex, uint32_t, uint32_t, uint32_t)
{
    static ComPtr<ID3D11Texture2D> copy;
    if (!copy || dotsWide != tex->width || dotsHigh != tex->height) {
        D3D11_TEXTURE2D_DESC d{};
        tex->texture->GetDesc(&d);
        d.Usage = D3D11_USAGE_STAGING;
        d.BindFlags = 0;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        copy.Reset();
        device->CreateTexture2D(&d, nullptr, &copy);
        dotsWide = tex->width, dotsHigh = tex->height;
        dots.resize(static_cast<size_t>(dotsWide) * dotsHigh);
    }
    context->CopyResource(copy.Get(), tex->texture.Get());
    D3D11_MAPPED_SUBRESOURCE map{};
    if (FAILED(context->Map(copy.Get(), 0, D3D11_MAP_READ, 0, &map)))
        return;
    for (uint32_t y = 0; y < dotsHigh; ++y)
        memcpy(&dots[static_cast<size_t>(y) * dotsWide], static_cast<const uint8_t*>(map.pData) + static_cast<size_t>(y) * map.RowPitch, dotsWide * 4ull);
    context->Unmap(copy.Get(), 0);
    isDrawn = true;
}
}
