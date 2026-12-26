/*
 * The Tapline Video source: the picture of a mirrored screen or of an app's video, from the video program of
 * Tapline (see shared/include/tapline/video_ring.h). Its sound is that of the receiver, on the same clock: from
 * the source "Tapline AirPlay", if there is one, or else from this one (see tapline-source.c).
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
extern "C" {
#include <obs-module.h>
#include <graphics/graphics.h>
#include <util/platform.h>
}
#include <windows.h>
#include <d3d11_1.h>
#include <dxgi1_2.h>
#include <wrl/client.h>
#include <algorithm>
#include <cstdio>
#include <cstring>
#include <cwchar>
#include <mutex>
#include <string>

#include "tapline/video_ring.h"
#include "tapline-common.h"

#define LOG_PREFIX "[tapline-airplay] video: "

using Microsoft::WRL::ComPtr;

namespace
{
    constexpr int64_t kSecond = 1000000000LL;
    constexpr int64_t kHeartbeatTimeout = 2 * kSecond;
    /// A time further away than this is wrong.
    constexpr int64_t kMaxDistance = 2 * kSecond;
    constexpr int kMaxFailures = 5;
    /// When a phone changes the quality, its video ends and another one begins: the last picture stays so long.
    constexpr int64_t kBreak = kSecond;

    enum class State { Missing, Idle, Other, Playing };

    struct Ring
    {
        uint32_t process = 0, number = 0, width = 0, height = 0, slots = 0;
        char receiver[16]{};
        bool operator==(const Ring& o) const
        {
            return process == o.process && number == o.number && width == o.width && height == o.height && slots == o.slots;
        }
    };

    struct SharedTexture
    {
        ComPtr<ID3D11Texture2D> texture;
        ComPtr<IDXGIKeyedMutex> mutex;
    };

    struct Video
    {
        obs_source_t* source = nullptr;
        tapline_source* sound = nullptr;
        std::mutex lock; // wanted, width, height
        std::string wanted;
        uint32_t width = 1920, height = 1080;

        // all of the rest belongs to the graphics thread
        HANDLE mapping = nullptr;
        tapline_video_header* header = nullptr;
        int64_t nextOpen = 0;
        Ring ring;
        int way = TAPLINE_VIDEO_TEXTURES;
        bool toldWay = false;
        int failures = 0;
        SharedTexture textures[TAPLINE_VIDEO_SLOTS];
        HANDLE pixelsMapping = nullptr;
        const uint8_t* pixels = nullptr;
        gs_texture_t* copy = nullptr; // ours: the last picture
        uint32_t copyWidth = 0, copyHeight = 0;
        int copyWay = -1;
        int64_t lastSeq = -1;
        int64_t lastPlaying = 0;
        int64_t lastShowing = 0; // in a scene, a preview or its settings
        char soundOf[16]{};
        bool visible = false;
        volatile bool isSoundOff = false; // "Never"
        volatile LONG state = static_cast<LONG>(State::Missing);
        volatile LONG shownWay = TAPLINE_VIDEO_TEXTURES;
    };

    void ForgetRing(Video* v)
    {
        for (auto& t : v->textures)
            t = {};
        if (v->pixels)
            ::UnmapViewOfFile(v->pixels);
        if (v->pixelsMapping)
            ::CloseHandle(v->pixelsMapping);
        v->pixels = nullptr;
        v->pixelsMapping = nullptr;
        v->ring = {};
        v->lastSeq = -1;
    }

    void Close(Video* v)
    {
        ForgetRing(v);
        if (v->header)
            ::UnmapViewOfFile(v->header);
        if (v->mapping)
            ::CloseHandle(v->mapping);
        v->header = nullptr;
        v->mapping = nullptr;
    }

    bool Open(Video* v)
    {
        HANDLE mapping = ::OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, TAPLINE_VIDEO_NAME);
        if (!mapping)
            return false;
        void* view = ::MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, sizeof(tapline_video_header));
        if (!view)
        {
            ::CloseHandle(mapping);
            return false;
        }
        v->mapping = mapping;
        v->header = static_cast<tapline_video_header*>(view);
        return true;
    }

    /// Of OBS's graphics card; 0: it doesn't use Direct3D 11.
    int64_t Adapter(ID3D11Device* device)
    {
        ComPtr<IDXGIDevice> dxgi;
        ComPtr<IDXGIAdapter> adapter;
        DXGI_ADAPTER_DESC description{};
        if (!device || FAILED(device->QueryInterface(IID_PPV_ARGS(&dxgi))) || FAILED(dxgi->GetAdapter(&adapter)) ||
            FAILED(adapter->GetDesc(&description)))
            return 0;
        return static_cast<int64_t>(description.AdapterLuid.HighPart) << 32 | description.AdapterLuid.LowPart;
    }

    ID3D11Device* Device()
    {
        return gs_get_device_type() == GS_DEVICE_DIRECT3D_11 ? static_cast<ID3D11Device*>(gs_get_device_obj()) : nullptr;
    }

    /// What there is now; false: it can't be read, or makes no sense. (The other side is another program.)
    bool ReadRing(const tapline_video_header* h, Ring& out)
    {
        for (int attempt = 0; attempt < 20; ++attempt)
        {
            const uint32_t before = h->change;
            MemoryBarrier();
            if (before & 1)
            {
                YieldProcessor();
                continue;
            }
            out.process = h->process;
            out.number = h->ring;
            out.width = h->width;
            out.height = h->height;
            out.slots = h->slots;
            std::memcpy(out.receiver, h->receiver, sizeof(out.receiver));
            MemoryBarrier();
            if (h->change != before)
                continue;
            out.receiver[sizeof(out.receiver) - 1] = 0;
            return out.width && out.height && out.width <= TAPLINE_VIDEO_MAX_SIDE && out.height <= TAPLINE_VIDEO_MAX_SIDE &&
                   out.slots && out.slots <= TAPLINE_VIDEO_SLOTS;
        }
        return false;
    }

    bool OpenTexture(Video* v, uint32_t slot, SharedTexture& out)
    {
        ID3D11Device* device = Device();
        ComPtr<ID3D11Device1> device1;
        if (!device || FAILED(device->QueryInterface(IID_PPV_ARGS(&device1))))
            return false;
        wchar_t name[96];
        std::swprintf(name, 96, TAPLINE_VIDEO_TEXTURE_NAME L".%u.%u.%u", v->ring.process, v->ring.number, slot);
        SharedTexture t;
        if (FAILED(device1->OpenSharedResourceByName(name, DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE, IID_PPV_ARGS(&t.texture))) ||
            FAILED(t.texture.As(&t.mutex)))
            return false;
        D3D11_TEXTURE2D_DESC d{};
        t.texture->GetDesc(&d);
        if (d.Width != v->ring.width || d.Height != v->ring.height || d.Format != DXGI_FORMAT_B8G8R8A8_UNORM || d.MipLevels != 1 ||
            d.ArraySize != 1 || d.SampleDesc.Count != 1)
            return false;
        out = t;
        return true;
    }

    bool OpenPixels(Video* v)
    {
        wchar_t name[96];
        std::swprintf(name, 96, TAPLINE_VIDEO_PIXELS_NAME L".%u.%u", v->ring.process, v->ring.number);
        v->pixelsMapping = ::OpenFileMappingW(FILE_MAP_READ, FALSE, name);
        if (!v->pixelsMapping)
            return false;
        const SIZE_T size = static_cast<SIZE_T>(v->ring.width) * 4 * v->ring.height * v->ring.slots;
        v->pixels = static_cast<const uint8_t*>(::MapViewOfFile(v->pixelsMapping, FILE_MAP_READ, 0, 0, size));
        if (!v->pixels)
        {
            ::CloseHandle(v->pixelsMapping);
            v->pixelsMapping = nullptr;
        }
        return v->pixels != nullptr;
    }

    /// Our own texture for the picture.
    bool MakeCopy(Video* v)
    {
        if (v->copy && v->copyWidth == v->ring.width && v->copyHeight == v->ring.height && v->copyWay == v->way)
            return true;
        if (v->copy)
            gs_texture_destroy(v->copy);
        v->copy = gs_texture_create(v->ring.width, v->ring.height, GS_BGRA, 1, nullptr, v->way == TAPLINE_VIDEO_PIXELS ? GS_DYNAMIC : 0);
        v->copyWidth = v->ring.width;
        v->copyHeight = v->ring.height;
        v->copyWay = v->way;
        v->visible = false;
        return v->copy != nullptr;
    }

    enum class Taken { Yes, Later, Failed };

    Taken TakeTexture(Video* v, uint32_t slot, const volatile int64_t& seq, int64_t wanted)
    {
        SharedTexture& t = v->textures[slot];
        if (!t.texture && !OpenTexture(v, slot, t))
            return Taken::Failed;
        const HRESULT got = t.mutex->AcquireSync(0, 0);
        if (got == static_cast<HRESULT>(WAIT_TIMEOUT))
            return Taken::Later;
        if (got != S_OK)
        {
            t = {};
            return Taken::Failed;
        }
        Taken result = Taken::Later;
        if (seq == wanted && MakeCopy(v))
        {
            ComPtr<ID3D11DeviceContext> context;
            Device()->GetImmediateContext(&context);
            context->CopyResource(static_cast<ID3D11Texture2D*>(gs_texture_get_obj(v->copy)), t.texture.Get());
            result = Taken::Yes;
        }
        t.mutex->ReleaseSync(0);
        return result;
    }

    Taken TakePixels(Video* v, uint32_t slot, const volatile int64_t& seq, int64_t wanted)
    {
        if (!v->pixels && !OpenPixels(v))
            return Taken::Failed;
        if (!MakeCopy(v))
            return Taken::Failed;
        const size_t size = static_cast<size_t>(v->ring.width) * 4 * v->ring.height;
        gs_texture_set_image(v->copy, v->pixels + size * slot, v->ring.width * 4, false);
        MemoryBarrier();
        // (overwritten meanwhile: the next one comes soon, and this one is nearly right)
        return seq == wanted ? Taken::Yes : Taken::Later;
    }

    /// Takes the newest picture that is due.
    void Pull(Video* v)
    {
        const int64_t now = static_cast<int64_t>(os_gettime_ns());
        std::string wanted;
        {
            std::lock_guard<std::mutex> guard(v->lock);
            wanted = v->wanted;
        }
        const auto rest = [&](State state) {
            ForgetRing(v);
            if (state == State::Idle && v->visible && now - v->lastPlaying < kBreak)
                return;
            v->visible = false;
            v->failures = 0;
            ::InterlockedExchange(&v->state, static_cast<LONG>(state));
        };
        if (!v->header)
        {
            if (now < v->nextOpen)
                return;
            v->nextOpen = now + kSecond / 4;
            if (!Open(v))
                return rest(State::Missing);
        }
        tapline_video_header* h = v->header;
        const bool isAlive = h->magic == TAPLINE_VIDEO_MAGIC && h->version == TAPLINE_VIDEO_VERSION;
        if (!isAlive)
        {
            Close(v);
            v->nextOpen = now + kSecond / 4;
            return rest(State::Missing);
        }
        // the card of the program, or the way through the memory
        const int64_t adapter = Adapter(Device());
        const int way = adapter && adapter == h->adapter && v->failures < kMaxFailures ? TAPLINE_VIDEO_TEXTURES : TAPLINE_VIDEO_PIXELS;
        Ring ring;
        const bool isShown = (h->flags & TAPLINE_VIDEO_SHOWN) && now - h->heartbeat_ns < kHeartbeatTimeout;
        const bool isReadable = ReadRing(h, ring);
        const bool isOurs = wanted.empty() || wanted == ring.receiver;
        // Somebody has to see it: else Tapline would go on for nobody when its window is closed. (For a moment
        // after that, too: a scene may come back.)
        if (obs_source_showing(v->source))
            v->lastShowing = now;
        const bool isSeen = now - v->lastShowing < kSecond && v->lastShowing;
        // (also while nothing plays: the first pictures are wanted, too)
        if (isSeen && (isOurs || !isShown))
            h->way[way].looks = now;
        if (!isShown || !isReadable)
            return rest(isShown && !isOurs ? State::Other : State::Idle);
        if (!isOurs)
            return rest(State::Other);
        if (!isSeen)
            return rest(State::Playing);
        if (!(ring == v->ring) || way != v->way)
        {
            const int failures = v->failures;
            ForgetRing(v);
            v->failures = failures;
            v->ring = ring;
            v->way = way;
        }
        if (way == TAPLINE_VIDEO_PIXELS && !v->toldWay)
        {
            v->toldWay = true;
            blog(LOG_WARNING, LOG_PREFIX "%s: the pictures go through the memory, which takes more of the processor",
                adapter == 0                 ? "OBS doesn't use Direct3D 11"
                : adapter != h->adapter      ? "OBS uses another graphics card than Tapline"
                                             : "the graphics card doesn't share the pictures");
        }
        ::InterlockedExchange(&v->shownWay, way);

        // the newest one that is due with this frame of OBS
        const int64_t frame = static_cast<int64_t>(obs_get_video_frame_time());
        tapline_video_way& from = h->way[way];
        int64_t best = -1;
        uint32_t bestSlot = 0;
        for (uint32_t i = 0; i < ring.slots; ++i)
        {
            const int64_t seq = from.slot[i].seq, due = from.slot[i].due_ns;
            const bool isDue = due <= frame || due - now > kMaxDistance;
            if (seq >= 0 && seq > best && isDue)
            {
                best = seq;
                bestSlot = i;
            }
        }
        if (best < 0)
        {
            // (a large picture has few slots: rather one that is a little early than none at all)
            uint32_t valid = 0;
            int64_t oldest = INT64_MAX;
            for (uint32_t i = 0; i < ring.slots; ++i)
            {
                const int64_t seq = from.slot[i].seq;
                if (seq < 0)
                    continue;
                ++valid;
                if (seq < oldest)
                {
                    oldest = seq;
                    bestSlot = i;
                }
            }
            if (valid + 1 >= ring.slots)
                best = oldest;
        }
        // (never back to one before, whatever the times say)
        if (best > v->lastSeq)
        {
            const volatile int64_t& seq = from.slot[bestSlot].seq;
            const Taken taken = way == TAPLINE_VIDEO_TEXTURES ? TakeTexture(v, bestSlot, seq, best) : TakePixels(v, bestSlot, seq, best);
            if (taken == Taken::Yes)
            {
                v->lastSeq = best;
                v->visible = true;
                // (through the memory: the textures aren't tried again until something else plays)
                if (way == TAPLINE_VIDEO_TEXTURES)
                    v->failures = 0;
            }
            else if (taken == Taken::Failed && way == TAPLINE_VIDEO_TEXTURES && ++v->failures == kMaxFailures)
                blog(LOG_WARNING, LOG_PREFIX "the shared textures can't be opened");
        }
        v->lastPlaying = now;
        ::InterlockedExchange(&v->state, static_cast<LONG>(State::Playing));
    }

    void Tick(void* data, float)
    {
        auto* v = static_cast<Video*>(data);
        obs_enter_graphics();
        const LONG before = v->state, beforeWay = v->shownWay;
        Pull(v);
        obs_leave_graphics();
        // (whatever the picture is of; without one what is wanted, or what was there last)
        if (v->ring.receiver[0])
            std::memcpy(v->soundOf, v->ring.receiver, sizeof(v->soundOf));
        std::string of;
        {
            std::lock_guard<std::mutex> guard(v->lock);
            of = v->wanted.empty() ? v->soundOf : v->wanted;
        }
        tapline_sound_set(v->sound, of.c_str(), v->visible);
        if (v->state != before || v->shownWay != beforeWay)
            obs_source_update_properties(v->source);
    }

    void Render(void* data, gs_effect_t*)
    {
        auto* v = static_cast<Video*>(data);
        if (!v->visible || !v->copy)
            return;
        uint32_t width, height;
        {
            std::lock_guard<std::mutex> guard(v->lock);
            width = v->width;
            height = v->height;
        }
        // as large as possible, in the middle
        const float scale = std::min(static_cast<float>(width) / v->copyWidth, static_cast<float>(height) / v->copyHeight);
        gs_effect_t* effect = obs_get_base_effect(OBS_EFFECT_DEFAULT);
        gs_effect_set_texture(gs_effect_get_param_by_name(effect, "image"), v->copy);
        gs_matrix_push();
        gs_matrix_translate3f((width - v->copyWidth * scale) / 2.f, (height - v->copyHeight * scale) / 2.f, 0.f);
        gs_matrix_scale3f(scale, scale, 1.f);
        while (gs_effect_loop(effect, "Draw"))
            gs_draw_sprite(v->copy, 0, v->copyWidth, v->copyHeight);
        gs_matrix_pop();
    }

    void Update(void* data, obs_data_t* settings)
    {
        auto* v = static_cast<Video*>(data);
        unsigned width = 0, height = 0;
        const char* size = obs_data_get_string(settings, "size");
        if (!size || std::sscanf(size, "%ux%u", &width, &height) != 2 || width < 16 || height < 16 || width > TAPLINE_VIDEO_MAX_SIDE ||
            height > TAPLINE_VIDEO_MAX_SIDE)
        {
            width = 1920;
            height = 1080;
        }
        const char* sound = obs_data_get_string(settings, "sound_from");
        tapline_sound_set_mode(v->sound, !sound ? TAPLINE_SOUND_AUTOMATIC
                                         : !std::strcmp(sound, "always") ? TAPLINE_SOUND_ALWAYS
                                         : !std::strcmp(sound, "never")  ? TAPLINE_SOUND_NEVER
                                                                         : TAPLINE_SOUND_AUTOMATIC);
        v->isSoundOff = sound && !std::strcmp(sound, "never");
        const char* id = obs_data_get_string(settings, "receiver");
        std::lock_guard<std::mutex> guard(v->lock);
        v->wanted = id ? id : "";
        v->width = width;
        v->height = height;
    }

    void Defaults(obs_data_t* settings)
    {
        obs_data_set_default_string(settings, "receiver", "");
        obs_data_set_default_string(settings, "size", "1920x1080");
        obs_data_set_default_string(settings, "sound_from", "automatic");
    }

    void* Create(obs_data_t* settings, obs_source_t* source)
    {
        auto* v = new Video;
        v->source = source;
        v->sound = tapline_sound_create(source);
        Update(v, settings);
        return v;
    }

    void Destroy(void* data)
    {
        auto* v = static_cast<Video*>(data);
        tapline_sound_destroy(v->sound);
        obs_enter_graphics();
        Close(v);
        if (v->copy)
            gs_texture_destroy(v->copy);
        obs_leave_graphics();
        delete v;
    }

    const char* StateText(const Video* v)
    {
        switch (v ? static_cast<State>(v->state) : State::Missing)
        {
        case State::Playing:
            return v->shownWay == TAPLINE_VIDEO_PIXELS
                       ? "Receiving. OBS can't take the pictures from Tapline's graphics card directly, so they go through the memory: this takes more of the processor. Let Windows run OBS and Tapline on the same graphics card to avoid it (Settings, System, Display, Graphics)."
                       : "Receiving.";
        case State::Idle:
            return "Ready. Mirror a screen or send a video to a receiver of Tapline.";
        case State::Other:
            return "Ready. Another receiver shows something now.";
        default:
            return "Ready. Mirror a screen or send a video to a receiver of Tapline. For this, \"Receive Video\" has to be on in the Tapline app, and its icon in the notification area.";
        }
    }

    const char* SoundText(const Video* v)
    {
        if (v && v->isSoundOff)
            return "No sound from this source.";
        switch (v ? tapline_sound_from(v->sound) : TAPLINE_SOUND_NOBODY)
        {
        case TAPLINE_SOUND_HERE:
            return "The sound comes from this source.";
        case TAPLINE_SOUND_THERE:
            return "The sound comes from the source \"Tapline AirPlay\", which is in the scene.";
        case TAPLINE_SOUND_TWIN:
            return "The sound comes from another source \"Tapline Video\", which is in the scene.";
        case TAPLINE_SOUND_NO_PICTURE:
            return "The sound comes from this source as soon as it shows a picture.";
        case TAPLINE_SOUND_FEED_OFF:
            return "No sound: \"Send Audio to OBS\" is off in the Tapline app.";
        default:
            return "No sound: the Tapline service isn't running.";
        }
    }

    obs_properties_t* Properties(void* data)
    {
        auto* v = static_cast<Video*>(data);
        obs_properties_t* props = obs_properties_create();
        obs_property_t* list = obs_properties_add_list(props, "receiver", "AirPlay Receiver", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        obs_property_list_add_string(list, "Any Receiver", "");
        HANDLE mapping = nullptr;
        const tapline_directory* directory = open_directory(&mapping);
        tapline_dir_entry entries[TAPLINE_MAX_RECEIVERS];
        const uint32_t count = directory ? read_directory(directory, entries, nullptr) : 0;
        close_directory(mapping, directory);
        std::string wanted;
        if (v)
        {
            std::lock_guard<std::mutex> guard(v->lock);
            wanted = v->wanted;
        }
        bool isListed = wanted.empty();
        for (uint32_t i = 0; i < count; ++i)
        {
            obs_property_list_add_string(list, entries[i].name, entries[i].id);
            isListed |= wanted == entries[i].id;
        }
        if (!isListed)
            obs_property_list_add_string(list, count ? "(removed receiver)" : "(Tapline isn't running)", wanted.c_str());

        obs_property_t* size = obs_properties_add_list(props, "size", "Size of the Source", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        for (const auto& [name, value] : { std::pair{ "1920 x 1080", "1920x1080" }, std::pair{ "1280 x 720", "1280x720" },
                 std::pair{ "2560 x 1440", "2560x1440" }, std::pair{ "3840 x 2160", "3840x2160" },
                 std::pair{ "1080 x 1920 (Upright)", "1080x1920" }, std::pair{ "1080 x 1080 (Square)", "1080x1080" } })
            obs_property_list_add_string(size, name, value);
        obs_property_set_long_description(size, "It stays the same, whatever plays: the picture is as large as possible in it, and what is left is transparent. So nothing jumps in the scene when a phone is turned.");
        obs_properties_add_text(props, "status", StateText(v), OBS_TEXT_INFO);
        obs_property_t* from = obs_properties_add_list(props, "sound_from", "Sound", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        obs_property_list_add_string(from, "Automatic", "automatic");
        obs_property_list_add_string(from, "Always", "always");
        obs_property_list_add_string(from, "Never", "never");
        obs_property_set_long_description(from, "Automatic: this source has the sound of what it shows, unless a \"Tapline AirPlay\" source of the same receiver is in the scene. Always: also music, and without a picture; with a \"Tapline AirPlay\" source it's heard twice.");
        obs_properties_add_text(props, "sound", SoundText(v), OBS_TEXT_INFO);
        return props;
    }

    uint32_t Width(void* data)
    {
        auto* v = static_cast<Video*>(data);
        std::lock_guard<std::mutex> guard(v->lock);
        return v->width;
    }

    uint32_t Height(void* data)
    {
        auto* v = static_cast<Video*>(data);
        std::lock_guard<std::mutex> guard(v->lock);
        return v->height;
    }
}

extern "C" void tapline_video_load(void)
{
    static obs_source_info info{};
    info.id = "tapline_airplay_video";
    info.type = OBS_SOURCE_TYPE_INPUT;
    info.output_flags = OBS_SOURCE_VIDEO | OBS_SOURCE_AUDIO | OBS_SOURCE_CUSTOM_DRAW | OBS_SOURCE_DO_NOT_DUPLICATE;
    info.get_name = [](void*) { return "Tapline Video"; };
    info.create = Create;
    info.destroy = Destroy;
    info.update = Update;
    info.get_defaults = Defaults;
    info.get_properties = Properties;
    info.activate = [](void* data) { tapline_sound_set_active(static_cast<Video*>(data)->sound, true); };
    info.deactivate = [](void* data) { tapline_sound_set_active(static_cast<Video*>(data)->sound, false); };
    info.video_tick = Tick;
    info.video_render = Render;
    info.get_width = Width;
    info.get_height = Height;
    info.icon_type = OBS_ICON_TYPE_CAMERA;
    obs_register_source(&info);
}
