/*
 * Tapline Now Playing: an OBS video source showing the track of a Tapline AirPlay receiver as a small card
 * (cover, title, artist, progress line), with show/hide rules and animations.
 * Reads Global\TaplineMeta.<id> (see audio_ring.h); the card is drawn with GDI+ (overlay-card.cpp).
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#include <obs-module.h>
#include <graphics/graphics.h>
#include <util/platform.h>
#include <util/bmem.h>

#include "overlay-card.h"
#include "tapline-common.h"

#include <algorithm>
#include <cmath>
#include <cstring>
#include <mutex>
#include <string>
#include <vector>

#define LOG_PREFIX "[tapline-airplay] "

using namespace tapline::overlay;

namespace
{
    constexpr int64_t HeartbeatTimeoutNs = 3'000'000'000LL;
    constexpr double PlayingGraceSeconds = 2.5;   // "while playing": stays up between tracks

    ULONG_PTR g_gdiplusToken = 0;
    gs_effect_t* g_effect = nullptr;   // draws premultiplied texels with an opacity

    enum class Show { Playing, Always, TrackChange };
    enum class Anim { None, Fade, SlideUp, SlideDown, SlideLeft, SlideRight, Scale, Pop };

    Anim AnimFrom(const char* s)
    {
        const std::string v = s ? s : "";
        if (v == "none") return Anim::None;
        if (v == "slide_up") return Anim::SlideUp;
        if (v == "slide_down") return Anim::SlideDown;
        if (v == "slide_left") return Anim::SlideLeft;
        if (v == "slide_right") return Anim::SlideRight;
        if (v == "scale") return Anim::Scale;
        if (v == "pop") return Anim::Pop;
        return Anim::Fade;
    }

    // OBS colours are 0xAABBGGRR; the card takes 0xAARRGGBB
    uint32_t ObsToArgb(long long c)
    {
        const auto v = static_cast<uint32_t>(c);
        return (v & 0xFF00FF00u) | ((v & 0xFFu) << 16) | ((v >> 16) & 0xFFu);
    }

    double EaseOutCubic(double t) { return 1 - std::pow(1 - t, 3); }
    double EaseOutBack(double t)
    {
        const double c1 = 1.70158, c3 = c1 + 1;
        return 1 + c3 * std::pow(t - 1, 3) + c1 * std::pow(t - 1, 2);
    }

    struct Settings
    {
        std::string receiver;
        CardStyle style;
        Show show = Show::Playing;
        double holdSeconds = 8;
        Anim animIn = Anim::SlideUp;
        Anim animOut = Anim::Fade;
        double animSeconds = 0.4;
        float opacity = 1.f;
    };

    struct Overlay
    {
        obs_source_t* source = nullptr;

        std::mutex mtx;          // settings (the UI thread) vs. tick/render (the graphics thread)
        Settings settings;
        bool settingsChanged = true;

        // graphics thread from here on
        Settings s;
        HANDLE dirMapping = nullptr;
        const tapline_directory* dir = nullptr;
        uint32_t dirChange = 0xFFFFFFFFu;
        std::string metaId;
        HANDLE metaMapping = nullptr;
        tapline_meta* meta = nullptr;
        double nextOpen = 0;

        uint32_t seenChange = 0xFFFFFFFFu;
        uint32_t trackVersion = 0;
        uint32_t artVersion = 0;
        bool firstRead = true;
        std::wstring title, artist, album;
        std::vector<uint8_t> artBytes;
        std::unique_ptr<Gdiplus::Bitmap> art;
        int artPx = 0;
        bool playing = false;
        bool hasProgress = false;
        int64_t positionMs = 0, positionAtNs = 0, durationMs = 0;

        double now = 0;
        double lastPlaying = -1e9;
        double holdUntil = -1e9;
        double anim = 0;         // 0 hidden .. 1 shown
        bool entering = false;

        bool contentDirty = true;
        int progressPx = -1;
        std::vector<uint8_t> pixels;
        int width = 1, height = 1;
        bool pixelsDirty = false;
        gs_texture_t* texture = nullptr;
        int texWidth = 0, texHeight = 0;
    };

    void CloseMeta(Overlay* o)
    {
        if (o->meta)
            UnmapViewOfFile(o->meta);
        if (o->metaMapping)
            CloseHandle(o->metaMapping);
        o->meta = nullptr;
        o->metaMapping = nullptr;
        o->metaId.clear();
        o->seenChange = 0xFFFFFFFFu;
        o->firstRead = true;
    }

    void CloseDirectory(Overlay* o)
    {
        CloseMeta(o);
        close_directory(o->dirMapping, o->dir);
        o->dir = nullptr;
        o->dirMapping = nullptr;
        o->dirChange = 0xFFFFFFFFu;
    }

    void ClearTrack(Overlay* o)
    {
        if (!o->title.empty() || !o->artist.empty() || o->art || o->playing || o->hasProgress)
            o->contentDirty = true;
        o->title.clear();
        o->artist.clear();
        o->album.clear();
        o->art.reset();
        o->artBytes.clear();
        o->playing = false;
        o->hasProgress = false;
    }

    tapline_meta* OpenMeta(const std::string& id, HANDLE* mappingOut)
    {
        const wchar_t* prefixes[] = { TAPLINE_META_NAME_GLOBAL, TAPLINE_META_NAME_LOCAL };

        for (const wchar_t* prefix : prefixes)
        {
            const std::wstring name = std::wstring(prefix) + L"." + std::wstring(id.begin(), id.end());
            HANDLE mapping = OpenFileMappingW(FILE_MAP_READ, FALSE, name.c_str());

            if (!mapping)
                continue;
            auto* meta = static_cast<tapline_meta*>(MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, TAPLINE_META_SIZE));

            if (!meta || meta->magic != TAPLINE_META_MAGIC || meta->version != TAPLINE_META_VERSION)
            {
                if (meta)
                    UnmapViewOfFile(meta);
                CloseHandle(mapping);
                continue;
            }
            *mappingOut = mapping;
            return meta;
        }
        return nullptr;
    }

    // finds the wanted receiver in the directory and opens its now-playing block
    void Connect(Overlay* o)
    {
        const int64_t nowNs = static_cast<int64_t>(os_gettime_ns());

        if (!o->dir)
        {
            if (o->now < o->nextOpen)
                return;
            o->nextOpen = o->now + 1.0;
            o->dir = open_directory(&o->dirMapping);

            if (!o->dir)
                return;
        }
        if (o->dir->magic != TAPLINE_DIR_MAGIC || nowNs - o->dir->heartbeat_ns > HeartbeatTimeoutNs)
        {
            CloseDirectory(o);
            ClearTrack(o);
            o->nextOpen = o->now + 1.0;
            return;
        }
        if (o->dir->change != o->dirChange || o->metaId.empty())
        {
            tapline_dir_entry entries[TAPLINE_MAX_RECEIVERS];
            const uint32_t count = read_directory(o->dir, entries, &o->dirChange);
            std::string id;

            for (uint32_t i = 0; i < count; i++)
            {
                if (o->s.receiver.empty() ? i == 0 : o->s.receiver == entries[i].id)
                {
                    id = entries[i].id;
                    break;
                }
            }
            if (id != o->metaId)
            {
                CloseMeta(o);
                ClearTrack(o);
            }
            if (!id.empty() && !o->meta && o->now >= o->nextOpen)
            {
                o->meta = OpenMeta(id, &o->metaMapping);
                o->nextOpen = o->now + 1.0;

                if (o->meta)
                {
                    o->metaId = id;
                    blog(LOG_INFO, LOG_PREFIX "now playing: showing receiver %s", id.c_str());
                }
            }
        }
    }

    // copies what changed (seqlock: the copy counts only if "change" is the same before and after)
    void ReadMeta(Overlay* o)
    {
        tapline_meta* m = o->meta;

        if (!m)
            return;
        if (m->magic != TAPLINE_META_MAGIC || static_cast<int64_t>(os_gettime_ns()) - m->heartbeat_ns > HeartbeatTimeoutNs)
        {
            CloseMeta(o);
            ClearTrack(o);
            return;
        }
        const uint32_t change = m->change;

        if (change == o->seenChange || (change & 1))
            return;
        MemoryBarrier();
        const uint32_t flags = m->flags;
        const uint32_t trackVersion = m->track_version;
        const uint32_t artVersion = m->art_version;
        const int64_t position = m->position_ms, at = m->position_at_ns, duration = m->duration_ms;
        char title[TAPLINE_META_TEXT_CHARS], artist[TAPLINE_META_TEXT_CHARS], album[TAPLINE_META_TEXT_CHARS];
        std::memcpy(title, const_cast<const char*>(m->title), sizeof(title));
        std::memcpy(artist, const_cast<const char*>(m->artist), sizeof(artist));
        std::memcpy(album, const_cast<const char*>(m->album), sizeof(album));
        title[sizeof(title) - 1] = artist[sizeof(artist) - 1] = album[sizeof(album) - 1] = 0;

        const bool newArt = artVersion != o->artVersion || o->firstRead;
        std::vector<uint8_t> bytes;

        if (newArt)
        {
            const uint32_t size = std::min<uint32_t>(static_cast<uint32_t>(m->art_size), TAPLINE_META_ART_MAX);
            bytes.assign(tapline_meta_art(m), tapline_meta_art(m) + size);
        }
        MemoryBarrier();

        if (m->change != change)
            return;   // written meanwhile: next tick
        o->seenChange = change;

        if (trackVersion != o->trackVersion || o->firstRead)
        {
            o->title = FromUtf8(title);
            o->artist = FromUtf8(artist);
            o->album = FromUtf8(album);

            // a new track: "for a few seconds when the track changes"
            if (!o->firstRead && !o->title.empty())
                o->holdUntil = o->now + o->s.holdSeconds;
            o->trackVersion = trackVersion;
            o->contentDirty = true;
        }
        if (newArt)
        {
            o->artBytes = std::move(bytes);
            o->art.reset();
            o->artPx = 0;
            o->artVersion = artVersion;
            o->contentDirty = true;
        }
        const bool playing = (flags & TAPLINE_META_PLAYING) != 0;

        if (playing && !o->playing && !o->firstRead && !o->title.empty())
            o->holdUntil = o->now + o->s.holdSeconds;   // playing again after a pause
        o->playing = playing;
        o->hasProgress = (flags & TAPLINE_META_PROGRESS) != 0 && duration > 0;
        o->positionMs = position;
        o->positionAtNs = at;
        o->durationMs = duration;
        o->contentDirty = true;
        o->firstRead = false;
    }

    double Progress(const Overlay* o)
    {
        if (!o->hasProgress || o->durationMs <= 0)
            return 0;
        double pos = static_cast<double>(o->positionMs);

        if (o->playing)
            pos += static_cast<double>(static_cast<int64_t>(os_gettime_ns()) - o->positionAtNs) / 1e6;
        return std::clamp(pos / static_cast<double>(o->durationMs), 0.0, 1.0);
    }

    bool WantVisible(const Overlay* o)
    {
        switch (o->s.show)
        {
        case Show::Always:
            return true;
        case Show::TrackChange:
            return o->meta && !o->title.empty() && o->now < o->holdUntil;
        default:
            return o->meta && !o->title.empty() && o->now - o->lastPlaying < PlayingGraceSeconds;
        }
    }

    void Redraw(Overlay* o)
    {
        const int artPx = ArtSize(o->s.style);

        if (o->s.style.showArt && !o->art && !o->artBytes.empty() && o->artPx != artPx)
        {
            o->art = DecodeArt(o->artBytes.data(), o->artBytes.size(), artPx);
            o->artPx = artPx;   // tried at this size (a broken cover isn't decoded again)
        }
        CardContent c;
        c.title = o->title;
        c.artist = o->artist;
        c.album = o->album;
        c.art = o->art.get();
        c.hasProgress = o->hasProgress;
        c.progress = Progress(o);
        RenderCard(o->s.style, c, o->pixels, o->width, o->height);
        o->pixelsDirty = true;
        o->contentDirty = false;
    }

    // ---- obs_source_info callbacks

    const char* GetName(void*)
    {
        return "Tapline Now Playing";
    }

    void Update(void* data, obs_data_t* settings)
    {
        auto* o = static_cast<Overlay*>(data);
        Settings s;
        s.receiver = obs_data_get_string(settings, "receiver");
        s.style.showArt = obs_data_get_bool(settings, "show_art");
        s.style.showAlbum = obs_data_get_bool(settings, "show_album");
        s.style.showProgress = obs_data_get_bool(settings, "show_progress");
        s.style.width = static_cast<int>(obs_data_get_int(settings, "width"));
        s.style.radius = static_cast<int>(obs_data_get_int(settings, "radius"));
        s.style.background = ObsToArgb(obs_data_get_int(settings, "bg_color"));
        s.style.text = ObsToArgb(obs_data_get_int(settings, "text_color"));
        s.style.accent = ObsToArgb(obs_data_get_int(settings, "accent_color"));

        if (obs_data_t* font = obs_data_get_obj(settings, "font"))
        {
            const char* face = obs_data_get_string(font, "face");
            s.style.font = FromUtf8(face && *face ? face : "Segoe UI");
            const long long size = obs_data_get_int(font, "size");
            s.style.fontSize = static_cast<float>(size > 0 ? size : 22);
            s.style.bold = true;   // the title is always semibold (the artist line regular); the font's own bold flag is not needed
            obs_data_release(font);
        }
        const std::string show = obs_data_get_string(settings, "show");
        s.show = show == "always" ? Show::Always : show == "track" ? Show::TrackChange : Show::Playing;
        s.holdSeconds = static_cast<double>(obs_data_get_int(settings, "hold_seconds"));
        s.animIn = AnimFrom(obs_data_get_string(settings, "anim_in"));
        s.animOut = AnimFrom(obs_data_get_string(settings, "anim_out"));
        s.animSeconds = std::max(0.05, static_cast<double>(obs_data_get_int(settings, "anim_ms")) / 1000.0);
        s.opacity = static_cast<float>(std::clamp<long long>(obs_data_get_int(settings, "opacity"), 0, 100)) / 100.f;

        const std::lock_guard<std::mutex> guard(o->mtx);
        o->settings = s;
        o->settingsChanged = true;
    }

    void Defaults(obs_data_t* settings)
    {
        obs_data_set_default_string(settings, "receiver", "");
        obs_data_set_default_bool(settings, "show_art", true);
        obs_data_set_default_bool(settings, "show_album", false);
        obs_data_set_default_bool(settings, "show_progress", true);
        obs_data_set_default_string(settings, "show", "playing");
        obs_data_set_default_int(settings, "hold_seconds", 8);
        obs_data_set_default_string(settings, "anim_in", "slide_up");
        obs_data_set_default_string(settings, "anim_out", "fade");
        obs_data_set_default_int(settings, "anim_ms", 400);
        obs_data_set_default_int(settings, "width", 440);
        obs_data_set_default_int(settings, "radius", 14);
        obs_data_set_default_int(settings, "opacity", 100);
        obs_data_set_default_int(settings, "bg_color", 0xE0181818);   // ABGR
        obs_data_set_default_int(settings, "text_color", 0xFFFFFFFF);
        obs_data_set_default_int(settings, "accent_color", 0xFF6BA800);   // #00A86B
        obs_data_t* font = obs_data_create();
        obs_data_set_string(font, "face", "Segoe UI");
        obs_data_set_int(font, "size", 22);
        obs_data_set_default_obj(settings, "font", font);
        obs_data_release(font);
    }

    void* Create(obs_data_t* settings, obs_source_t* source)
    {
        auto* o = new Overlay();
        o->source = source;
        Update(o, settings);
        return o;
    }

    void Destroy(void* data)
    {
        auto* o = static_cast<Overlay*>(data);
        CloseDirectory(o);

        if (o->texture)
        {
            obs_enter_graphics();
            gs_texture_destroy(o->texture);
            obs_leave_graphics();
        }
        delete o;
    }

    void Tick(void* data, float seconds)
    {
        auto* o = static_cast<Overlay*>(data);
        o->now += seconds;
        {
            const std::lock_guard<std::mutex> guard(o->mtx);

            if (o->settingsChanged)
            {
                const bool receiverChanged = o->settings.receiver != o->s.receiver;
                const bool artSizeChanged = ArtSize(o->settings.style) != ArtSize(o->s.style);
                o->s = o->settings;
                o->settingsChanged = false;
                o->contentDirty = true;

                if (receiverChanged)
                {
                    CloseMeta(o);
                    ClearTrack(o);
                    o->dirChange = 0xFFFFFFFFu;
                }
                if (artSizeChanged)
                {
                    o->art.reset();
                    o->artPx = 0;
                }
            }
        }
        Connect(o);
        ReadMeta(o);

        if (o->playing)
            o->lastPlaying = o->now;

        const bool want = WantVisible(o);
        const double step = seconds / o->s.animSeconds;

        if (want)
        {
            o->entering = true;
            o->anim = (o->s.animIn == Anim::None) ? 1.0 : std::min(1.0, o->anim + step);
        }
        else
        {
            o->entering = false;
            o->anim = (o->s.animOut == Anim::None) ? 0.0 : std::max(0.0, o->anim - step);
        }
        if (o->anim <= 0)
            return;

        // the progress line moves: redraw when its filled part grows by a pixel
        if (o->hasProgress && o->s.style.showProgress)
        {
            const int px = static_cast<int>(std::lround(Progress(o) * ProgressWidth(o->s.style)));

            if (px != o->progressPx)
            {
                o->progressPx = px;
                o->contentDirty = true;
            }
        }
        if (o->contentDirty)
            Redraw(o);
    }

    void Render(void* data, gs_effect_t*)
    {
        auto* o = static_cast<Overlay*>(data);

        if (o->anim <= 0 || o->pixels.empty())
            return;
        if (o->pixelsDirty || !o->texture)
        {
            if (!o->texture || o->texWidth != o->width || o->texHeight != o->height)
            {
                if (o->texture)
                    gs_texture_destroy(o->texture);
                o->texture = gs_texture_create(o->width, o->height, GS_BGRA, 1, nullptr, GS_DYNAMIC);
                o->texWidth = o->width;
                o->texHeight = o->height;
            }
            if (o->texture)
                gs_texture_set_image(o->texture, o->pixels.data(), o->width * 4, false);
            o->pixelsDirty = false;
        }
        if (!o->texture)
            return;

        // the animation: eased progress of appearing (entering) or of disappearing
        const Anim anim = o->entering ? o->s.animIn : o->s.animOut;
        const double t = std::clamp(o->anim, 0.0, 1.0);
        const double e = o->entering ? (anim == Anim::Pop ? EaseOutBack(t) : EaseOutCubic(t)) : 1 - EaseOutCubic(1 - t);
        float alpha = static_cast<float>(anim == Anim::None ? 1.0 : std::clamp(o->entering ? EaseOutCubic(t) : t, 0.0, 1.0));
        float dx = 0, dy = 0, scale = 1;
        const float w = static_cast<float>(o->width), h = static_cast<float>(o->height);
        const float rest = static_cast<float>(1 - e);

        switch (anim)
        {
        case Anim::SlideUp: dy = h * 0.6f * rest; break;
        case Anim::SlideDown: dy = -h * 0.6f * rest; break;
        case Anim::SlideLeft: dx = w * 0.12f * rest; break;
        case Anim::SlideRight: dx = -w * 0.12f * rest; break;
        case Anim::Scale: scale = static_cast<float>(0.85 + 0.15 * e); break;
        case Anim::Pop: scale = static_cast<float>(0.6 + 0.4 * e); break;
        default: break;
        }
        const float opacity = alpha * o->s.opacity;

        if (opacity <= 0.001f)
            return;
        gs_effect_t* effect = g_effect ? g_effect : obs_get_base_effect(OBS_EFFECT_PREMULTIPLIED_ALPHA);

        gs_blend_state_push();
        gs_blend_function(GS_BLEND_ONE, GS_BLEND_INVSRCALPHA);
        gs_matrix_push();
        gs_matrix_translate3f(w / 2 + dx, h / 2 + dy, 0);
        gs_matrix_scale3f(scale, scale, 1);
        gs_matrix_translate3f(-w / 2, -h / 2, 0);

        gs_effect_set_texture(gs_effect_get_param_by_name(effect, "image"), o->texture);

        if (g_effect)
            gs_effect_set_float(gs_effect_get_param_by_name(effect, "opacity"), opacity);
        while (gs_effect_loop(effect, "Draw"))
            gs_draw_sprite(o->texture, 0, o->width, o->height);

        gs_matrix_pop();
        gs_blend_state_pop();
    }

    uint32_t GetWidth(void* data)
    {
        auto* o = static_cast<Overlay*>(data);
        const std::lock_guard<std::mutex> guard(o->mtx);
        return static_cast<uint32_t>(std::max(1, o->settings.style.width));
    }

    uint32_t GetHeight(void* data)
    {
        auto* o = static_cast<Overlay*>(data);
        const std::lock_guard<std::mutex> guard(o->mtx);
        return static_cast<uint32_t>(std::max(1, CardHeight(o->settings.style)));
    }

    bool ShowModified(obs_properties_t* props, obs_property_t*, obs_data_t* settings)
    {
        const std::string show = obs_data_get_string(settings, "show");
        obs_property_set_visible(obs_properties_get(props, "hold_seconds"), show == "track");
        return true;
    }

    void AddAnimations(obs_property_t* list)
    {
        obs_property_list_add_string(list, "None", "none");
        obs_property_list_add_string(list, "Fade", "fade");
        obs_property_list_add_string(list, "Slide up", "slide_up");
        obs_property_list_add_string(list, "Slide down", "slide_down");
        obs_property_list_add_string(list, "Slide from the right", "slide_left");
        obs_property_list_add_string(list, "Slide from the left", "slide_right");
        obs_property_list_add_string(list, "Scale", "scale");
        obs_property_list_add_string(list, "Pop", "pop");
    }

    obs_properties_t* Properties(void* data)
    {
        auto* o = static_cast<Overlay*>(data);
        obs_properties_t* props = obs_properties_create();

        // the receivers, by name (as in the Tapline AirPlay source)
        obs_property_t* list = obs_properties_add_list(props, "receiver", "AirPlay receiver", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        HANDLE mapping = nullptr;
        const tapline_directory* dir = open_directory(&mapping);
        tapline_dir_entry entries[TAPLINE_MAX_RECEIVERS];
        const uint32_t count = dir ? read_directory(dir, entries, nullptr) : 0;
        close_directory(mapping, dir);
        std::string first = count ? std::string("First receiver (") + entries[0].name + ")" : "First receiver";
        obs_property_list_add_string(list, first.c_str(), "");
        std::string wanted;

        if (o)
        {
            const std::lock_guard<std::mutex> guard(o->mtx);
            wanted = o->settings.receiver;
        }
        bool listed = false;

        for (uint32_t i = 0; i < count; i++)
        {
            obs_property_list_add_string(list, entries[i].name, entries[i].id);
            listed |= wanted == entries[i].id;
        }
        if (!wanted.empty() && !listed)
            obs_property_list_add_string(list, "(removed receiver)", wanted.c_str());

        obs_property_t* show = obs_properties_add_list(props, "show", "Show", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        obs_property_list_add_string(show, "While playing", "playing");
        obs_property_list_add_string(show, "When the track changes, for a few seconds", "track");
        obs_property_list_add_string(show, "Always", "always");
        obs_property_set_modified_callback(show, ShowModified);
        obs_property_t* hold = obs_properties_add_int_slider(props, "hold_seconds", "Seconds shown", 2, 60, 1);
        obs_property_int_set_suffix(hold, " s");

        obs_properties_add_bool(props, "show_art", "Album art");
        obs_properties_add_bool(props, "show_album", "Album name");
        obs_properties_add_bool(props, "show_progress", "Progress line (when the app sends the position)");

        obs_property_t* in = obs_properties_add_list(props, "anim_in", "Appear", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        AddAnimations(in);
        obs_property_t* out = obs_properties_add_list(props, "anim_out", "Disappear", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        AddAnimations(out);
        obs_property_t* ms = obs_properties_add_int_slider(props, "anim_ms", "Animation length", 100, 2000, 50);
        obs_property_int_set_suffix(ms, " ms");

        obs_property_t* width = obs_properties_add_int_slider(props, "width", "Width", 240, 1400, 10);
        obs_property_int_set_suffix(width, " px");
        obs_properties_add_font(props, "font", "Font (its size sets the height)");
        obs_property_t* radius = obs_properties_add_int_slider(props, "radius", "Corner radius", 0, 60, 1);
        obs_property_int_set_suffix(radius, " px");
        obs_property_t* opacity = obs_properties_add_int_slider(props, "opacity", "Opacity", 0, 100, 1);
        obs_property_int_set_suffix(opacity, "%");
        obs_properties_add_color_alpha(props, "bg_color", "Background");
        obs_properties_add_color_alpha(props, "text_color", "Text");
        obs_properties_add_color_alpha(props, "accent_color", "Progress line");
        return props;
    }
}

extern "C" void tapline_overlay_load(void)
{
    Gdiplus::GdiplusStartupInput input;
    Gdiplus::GdiplusStartup(&g_gdiplusToken, &input, nullptr);

    if (char* path = obs_module_file("overlay.effect"))
    {
        obs_enter_graphics();
        g_effect = gs_effect_create_from_file(path, nullptr);
        obs_leave_graphics();

        if (!g_effect)
            blog(LOG_WARNING, LOG_PREFIX "overlay.effect didn't load: fades are off");
        bfree(path);
    }
    static obs_source_info info{};
    info.id = "tapline_now_playing";
    info.type = OBS_SOURCE_TYPE_INPUT;
    info.output_flags = OBS_SOURCE_VIDEO | OBS_SOURCE_CUSTOM_DRAW;
    info.get_name = GetName;
    info.create = Create;
    info.destroy = Destroy;
    info.update = Update;
    info.get_defaults = Defaults;
    info.get_properties = Properties;
    info.video_tick = Tick;
    info.video_render = Render;
    info.get_width = GetWidth;
    info.get_height = GetHeight;
    info.icon_type = OBS_ICON_TYPE_TEXT;
    obs_register_source(&info);
}

extern "C" void tapline_overlay_unload(void)
{
    if (g_effect)
    {
        obs_enter_graphics();
        gs_effect_destroy(g_effect);
        obs_leave_graphics();
        g_effect = nullptr;
    }
    if (g_gdiplusToken)
    {
        Gdiplus::GdiplusShutdown(g_gdiplusToken);
        g_gdiplusToken = 0;
    }
}
