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
#include <utility>
#include <vector>

#define LOG_PREFIX "[tapline-airplay] "

using namespace tapline::overlay;

namespace
{
    constexpr int64_t HeartbeatTimeoutNs = 3'000'000'000LL;
    constexpr double PlayingGraceSeconds = 2.5;   // "while playing": stays up between tracks

    ULONG_PTR g_gdiplusToken = 0;
    gs_effect_t* g_effect = nullptr;   // draws premultiplied texels with an opacity

    enum class Show { Playing, Always, TrackChange, Request };
    // the sender's new song starts (audio, position) a moment before its title comes: what isn't a new title for
    // sure waits this long for one before the card shows the song it knows
    constexpr double TitleWaitSeconds = 3.0;
    constexpr int64_t OtherSongMs = 1500;   // another length by more than this: another song
    constexpr int64_t JumpMs = 3000;   // the position moved this far from where it should be: a restart or a seek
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
        bool showOnRequest = false;   // "when the track changes": also when a chat bot asks for the song (!song)
        Anim animIn = Anim::SlideUp;
        Anim animOut = Anim::Fade;
        double animSeconds = 0.4;
        float opacity = 1.f;
        int margins[4] = { 0, 0, 0, 0 };
        bool slideFade = false;   // slides fade too   // left, top, right, bottom: room between the card and the source's edges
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
        uint32_t showCount = 0;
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
        double showAt = 0;       // > 0: show then, unless a new title comes first (that shows at once)
        double titleAt = -1e9;   // when the title last changed
        bool titleOutdated = false;   // another song plays already, its title is still to come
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
        o->showAt = 0;
        o->titleOutdated = false;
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
        const uint32_t showCount = m->show_count;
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

        const bool newTrack = trackVersion != o->trackVersion;

        if (newTrack || o->firstRead)
        {
            o->title = FromUtf8(title);
            o->artist = FromUtf8(artist);
            o->album = FromUtf8(album);

            // a new track: "for a few seconds when the track changes"
            if (!o->firstRead && !o->title.empty())
                o->holdUntil = o->now + o->s.holdSeconds;
            o->trackVersion = trackVersion;
            o->titleAt = o->now;
            o->titleOutdated = false;
            o->showAt = 0;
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
        const bool hasProgress = (flags & TAPLINE_META_PROGRESS) != 0 && duration > 0;
        // the title that has just come belongs to what starts now; else a change below may be the next song
        const bool freshTitle = newTrack || o->now - o->titleAt < TitleWaitSeconds;
        bool cue = playing && !o->playing;   // playing again after a pause

        // the same track from the start again (or a seek): shown as for a new track
        if (hasProgress && o->hasProgress)
        {
            if (!freshTitle && std::llabs(duration - o->durationMs) > OtherSongMs)
            {
                o->titleOutdated = true;
                o->holdUntil = -1e9;   // a card still up for the last song goes
            }

            const double expected = static_cast<double>(o->positionMs) +
                (o->playing ? static_cast<double>(at - o->positionAtNs) / 1e6 : 0.0);

            cue |= playing && std::abs(static_cast<double>(position) - expected) > JumpMs;
        }
        if (cue && !o->firstRead && !freshTitle && !o->title.empty())
            o->showAt = o->now + TitleWaitSeconds;
        // a chat bot asked for the song (!song)
        if (!o->firstRead && showCount != o->showCount && !o->title.empty() &&
            (o->s.show == Show::Request || (o->s.show == Show::TrackChange && o->s.showOnRequest)))
            o->holdUntil = o->now + o->s.holdSeconds;
        o->showCount = showCount;
        o->playing = playing;
        o->hasProgress = hasProgress;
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
            // always while there is a song (nothing once the sender disconnects)
            return o->meta && !o->title.empty();
        case Show::TrackChange:
        case Show::Request:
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
        s.style.background = ObsToArgb(obs_data_get_int(settings, "bg_color")) | 0xFF000000u;   // see-through only by the opacity slider
        s.style.artRight = std::string(obs_data_get_string(settings, "art_side")) == "right";
        s.style.text = ObsToArgb(obs_data_get_int(settings, "text_color"));
        s.style.accent = ObsToArgb(obs_data_get_int(settings, "accent_color"));
        s.style.barTrack = ObsToArgb(obs_data_get_int(settings, "bar_track_color"));
        s.style.subText = ObsToArgb(obs_data_get_int(settings, "sub_color"));
        const auto width = [&](const char* key) { return static_cast<float>(std::clamp<long long>(obs_data_get_int(settings, key), 0, 20)); };
        s.style.titleOutline = ObsToArgb(obs_data_get_int(settings, "title_outline_color"));
        s.style.titleOutlineWidth = width("title_outline_width");
        s.style.subOutline = ObsToArgb(obs_data_get_int(settings, "sub_outline_color"));
        s.style.subOutlineWidth = width("sub_outline_width");
        s.style.border = ObsToArgb(obs_data_get_int(settings, "border_color"));
        s.style.borderWidth = width("border_width");
        s.style.artBorder = ObsToArgb(obs_data_get_int(settings, "art_border_color"));
        s.style.artBorderWidth = width("art_border_width");
        s.style.barBorder = ObsToArgb(obs_data_get_int(settings, "bar_border_color"));
        s.style.barBorderWidth = width("bar_border_width");

        if (obs_data_t* sub = obs_data_get_obj(settings, "sub_font"))
        {
            const char* face = obs_data_get_string(sub, "face");
            s.style.subFont = FromUtf8(face && *face ? face : "Segoe UI");
            const long long size = obs_data_get_int(sub, "size");
            s.style.subFontSize = static_cast<float>(size > 0 ? size : 18);
            obs_data_release(sub);
        }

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
        s.show = show == "always" ? Show::Always : show == "track" ? Show::TrackChange : show == "request" ? Show::Request : Show::Playing;
        // "track_request": on track changes and when a chat bot asks
        s.showOnRequest = show == "track_request";
        if (show == "track_request")
            s.show = Show::TrackChange;
        s.holdSeconds = static_cast<double>(obs_data_get_int(settings, "hold_seconds"));
        s.animIn = AnimFrom(obs_data_get_string(settings, "anim_in"));
        s.animOut = AnimFrom(obs_data_get_string(settings, "anim_out"));
        s.animSeconds = std::max(0.05, static_cast<double>(obs_data_get_int(settings, "anim_ms")) / 1000.0);
        s.slideFade = obs_data_get_bool(settings, "slide_fade");
        s.style.backgroundOpacity = static_cast<float>(std::clamp<long long>(obs_data_get_int(settings, "bg_opacity"), 0, 100)) / 100.f;
        s.style.contentOpacity = static_cast<float>(std::clamp<long long>(obs_data_get_int(settings, "content_opacity"), 0, 100)) / 100.f;
        s.margins[0] = static_cast<int>(obs_data_get_int(settings, "margin_left"));
        s.margins[1] = static_cast<int>(obs_data_get_int(settings, "margin_top"));
        s.margins[2] = static_cast<int>(obs_data_get_int(settings, "margin_right"));
        s.margins[3] = static_cast<int>(obs_data_get_int(settings, "margin_bottom"));
        for (int& m : s.margins)
            m = std::clamp(m, 0, 2000);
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
        obs_data_set_default_string(settings, "art_side", "left");
        obs_data_set_default_string(settings, "anim_in", "slide_up");
        obs_data_set_default_string(settings, "anim_out", "fade");
        obs_data_set_default_int(settings, "anim_ms", 400);
        obs_data_set_default_int(settings, "width", 440);
        obs_data_set_default_int(settings, "radius", 14);
        obs_data_set_default_int(settings, "opacity", 100);
        obs_data_set_default_int(settings, "bg_opacity", 100);
        obs_data_set_default_int(settings, "content_opacity", 100);
        obs_data_set_default_bool(settings, "slide_fade", false);
        obs_data_set_default_int(settings, "margin_top", 0);
        obs_data_set_default_int(settings, "margin_bottom", 0);
        obs_data_set_default_int(settings, "margin_left", 0);
        obs_data_set_default_int(settings, "margin_right", 0);
        obs_data_set_default_int(settings, "bg_color", 0xFF181818);   // ABGR
        obs_data_set_default_int(settings, "text_color", 0xFFFFFFFF);
        obs_data_set_default_int(settings, "accent_color", 0xFF6BA800);   // #00A86B
        obs_data_set_default_int(settings, "bar_track_color", 0x33FFFFFF);
        obs_data_set_default_int(settings, "sub_color", 0xADFFFFFF);
        for (const char* key : { "title_outline", "sub_outline", "border", "art_border", "bar_border" })
        {
            obs_data_set_default_int(settings, (std::string(key) + "_color").c_str(), 0xFF000000);
            obs_data_set_default_int(settings, (std::string(key) + "_width").c_str(), 1);
        }
        obs_data_t* subFont = obs_data_create();
        obs_data_set_string(subFont, "face", "Segoe UI");
        obs_data_set_int(subFont, "size", 18);
        obs_data_set_default_obj(settings, "sub_font", subFont);
        obs_data_release(subFont);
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

        if (o->showAt > 0 && o->now >= o->showAt)
        {
            o->showAt = 0;

            // no other title came: it is the same song (an outdated title waits for the new one)
            if (!o->titleOutdated && !o->title.empty())
                o->holdUntil = o->now + o->s.holdSeconds;
        }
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
        const bool slide = anim == Anim::SlideUp || anim == Anim::SlideDown || anim == Anim::SlideLeft || anim == Anim::SlideRight;
        float alpha = static_cast<float>(anim == Anim::None || (slide && !o->s.slideFade) ? 1.0 : std::clamp(o->entering ? EaseOutCubic(t) : t, 0.0, 1.0));
        float dx = 0, dy = 0, scale = 1;
        const float w = static_cast<float>(o->width), h = static_cast<float>(o->height);

        // the card rests at the margins inside the source; slides move it in from beyond the source's edge (or out past
        // it) and draw only the part inside the source, so it appears from the edge
        const float ml = static_cast<float>(o->s.margins[0]), mt = static_cast<float>(o->s.margins[1]);
        const float W = w + ml + static_cast<float>(o->s.margins[2]), H = h + mt + static_cast<float>(o->s.margins[3]);
        float px = ml, py = mt;
        uint32_t srcX = 0, srcY = 0, srcW = static_cast<uint32_t>(o->width), srcH = static_cast<uint32_t>(o->height);

        if (slide)
        {
            const float shown = static_cast<float>(std::clamp(o->entering ? EaseOutCubic(t) : 1 - EaseOutCubic(1 - t), 0.0, 1.0));
            // where the card comes from (entering) or goes to (leaving): +1 below/right, -1 above/left
            int sx = 0, sy = 0;
            switch (anim)
            {
            case Anim::SlideUp: sy = o->entering ? 1 : -1; break;      // moves up
            case Anim::SlideDown: sy = o->entering ? -1 : 1; break;    // moves down
            case Anim::SlideLeft: sx = o->entering ? 1 : -1; break;    // moves left
            default: sx = o->entering ? -1 : 1; break;                 // moves right
            }
            const float hidden = 1.f - shown;
            if (sy > 0) py = mt + (H - mt) * hidden;
            if (sy < 0) py = mt - (mt + h) * hidden;
            if (sx > 0) px = ml + (W - ml) * hidden;
            if (sx < 0) px = ml - (ml + w) * hidden;
            px = std::round(px);
            py = std::round(py);

            // clip the card to the source
            const float x0 = std::max(px, 0.f), y0 = std::max(py, 0.f);
            const float x1 = std::min(px + w, W), y1 = std::min(py + h, H);

            if (x1 - x0 < 1.f || y1 - y0 < 1.f)
                return;
            srcX = static_cast<uint32_t>(x0 - px);
            srcY = static_cast<uint32_t>(y0 - py);
            srcW = static_cast<uint32_t>(x1 - x0);
            srcH = static_cast<uint32_t>(y1 - y0);
            dx = x0 - ml;
            dy = y0 - mt;
        }
        else if (anim == Anim::Scale)
            scale = static_cast<float>(0.85 + 0.15 * e);
        else if (anim == Anim::Pop)
            scale = static_cast<float>(0.6 + 0.4 * e);
        const float opacity = alpha * o->s.opacity;

        if (opacity <= 0.001f)
            return;
        gs_effect_t* effect = g_effect ? g_effect : obs_get_base_effect(OBS_EFFECT_PREMULTIPLIED_ALPHA);

        gs_blend_state_push();
        gs_blend_function(GS_BLEND_ONE, GS_BLEND_INVSRCALPHA);
        gs_matrix_push();
        gs_matrix_translate3f(ml + w / 2 + dx, mt + h / 2 + dy, 0);
        gs_matrix_scale3f(scale, scale, 1);
        gs_matrix_translate3f(-w / 2, -h / 2, 0);
        const bool whole = srcX == 0 && srcY == 0 && srcW == static_cast<uint32_t>(o->width) && srcH == static_cast<uint32_t>(o->height);

        gs_effect_set_texture(gs_effect_get_param_by_name(effect, "image"), o->texture);

        if (g_effect)
            gs_effect_set_float(gs_effect_get_param_by_name(effect, "opacity"), opacity);
        while (gs_effect_loop(effect, "Draw"))
        {
            if (whole)
                gs_draw_sprite(o->texture, 0, o->width, o->height);
            else
                gs_draw_sprite_subregion(o->texture, 0, srcX, srcY, srcW, srcH);
        }

        gs_matrix_pop();
        gs_blend_state_pop();
    }

    uint32_t GetWidth(void* data)
    {
        auto* o = static_cast<Overlay*>(data);
        const std::lock_guard<std::mutex> guard(o->mtx);
        return static_cast<uint32_t>(std::max(1, o->settings.style.width + o->settings.margins[0] + o->settings.margins[2]));
    }

    uint32_t GetHeight(void* data)
    {
        auto* o = static_cast<Overlay*>(data);
        const std::lock_guard<std::mutex> guard(o->mtx);
        return static_cast<uint32_t>(std::max(1, CardHeight(o->settings.style) + o->settings.margins[1] + o->settings.margins[3]));
    }

    bool ShowModified(obs_properties_t* props, obs_property_t*, obs_data_t* settings)
    {
        const std::string show = obs_data_get_string(settings, "show");
        obs_property_set_visible(obs_properties_get(props, "hold_seconds"), show == "track" || show == "request" || show == "track_request");
        return true;
    }

    // the slide names say which way the card moves
    void AddAnimations(obs_property_t* list, bool in)
    {
        obs_property_list_add_string(list, "None", "none");
        obs_property_list_add_string(list, "Fade", "fade");
        obs_property_list_add_string(list, in ? "Slide in from the bottom" : "Slide out at the top", "slide_up");
        obs_property_list_add_string(list, in ? "Slide in from the top" : "Slide out at the bottom", "slide_down");
        obs_property_list_add_string(list, in ? "Slide in from the right" : "Slide out to the left", "slide_left");
        obs_property_list_add_string(list, in ? "Slide in from the left" : "Slide out to the right", "slide_right");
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
        obs_property_list_add_string(show, "When the track changes (for a few seconds)", "track");
        obs_property_list_add_string(show, "When a chat bot asks, !song (for a few seconds)", "request");
        obs_property_list_add_string(show, "When the track changes or a chat bot asks (for a few seconds)", "track_request");
        obs_property_list_add_string(show, "Always", "always");
        obs_property_set_modified_callback(show, ShowModified);
        obs_property_t* hold = obs_properties_add_int_slider(props, "hold_seconds", "Seconds shown", 2, 60, 1);
        obs_property_int_set_suffix(hold, " s");

        obs_properties_add_bool(props, "show_art", "Album art");
        obs_property_t* side = obs_properties_add_list(props, "art_side", "Album art side", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        obs_property_list_add_string(side, "Left", "left");
        obs_property_list_add_string(side, "Right", "right");
        obs_properties_add_bool(props, "show_album", "Album name");
        obs_properties_add_bool(props, "show_progress", "Progress line (when the app sends the position)");

        obs_property_t* in = obs_properties_add_list(props, "anim_in", "Appear", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        AddAnimations(in, true);
        obs_property_t* out = obs_properties_add_list(props, "anim_out", "Disappear", OBS_COMBO_TYPE_LIST, OBS_COMBO_FORMAT_STRING);
        AddAnimations(out, false);
        obs_properties_add_bool(props, "slide_fade", "Fade while sliding");
        obs_property_t* ms = obs_properties_add_int_slider(props, "anim_ms", "Animation length", 100, 2000, 50);
        obs_property_int_set_suffix(ms, " ms");

        obs_property_t* width = obs_properties_add_int_slider(props, "width", "Width", 240, 1400, 10);
        obs_property_int_set_suffix(width, " px");
        for (const auto& [key, label] : { std::pair{ "margin_top", "Space above" }, std::pair{ "margin_bottom", "Space below" },
                 std::pair{ "margin_left", "Space on the left" }, std::pair{ "margin_right", "Space on the right" } })
        {
            obs_property_t* margin = obs_properties_add_int(props, key, label, 0, 2000, 1);
            obs_property_int_set_suffix(margin, " px");
            obs_property_set_long_description(margin, "Room between the card and the source's edge: the source grows by it, the card rests this far in, and slides still start beyond the edge");
        }
        obs_properties_add_font(props, "font", "Title font (its size sets the height)");
        obs_property_t* radius = obs_properties_add_int_slider(props, "radius", "Corner radius", 0, 60, 1);
        obs_property_int_set_suffix(radius, " px");
        obs_property_t* opacity = obs_properties_add_int_slider(props, "opacity", "Opacity (whole card)", 0, 100, 1);
        obs_property_int_set_suffix(opacity, "%");
        obs_property_t* bgOpacity = obs_properties_add_int_slider(props, "bg_opacity", "Background opacity", 0, 100, 1);
        obs_property_int_set_suffix(bgOpacity, "%");
        obs_property_t* contentOpacity = obs_properties_add_int_slider(props, "content_opacity", "Text and album art opacity", 0, 100, 1);
        obs_property_int_set_suffix(contentOpacity, "%");
        const auto borderWidth = [&](const char* key, const char* label) {
            obs_property_t* p = obs_properties_add_int_slider(props, key, label, 0, 10, 1);
            obs_property_int_set_suffix(p, " px");
        };
        obs_properties_add_color(props, "bg_color", "Background");
        obs_properties_add_color_alpha(props, "border_color", "Background border");
        borderWidth("border_width", "Background border width");

        obs_properties_add_color_alpha(props, "text_color", "Title colour");
        obs_properties_add_color_alpha(props, "title_outline_color", "Title outline");
        borderWidth("title_outline_width", "Title outline width");

        obs_properties_add_font(props, "sub_font", "Artist / album font");
        obs_properties_add_color_alpha(props, "sub_color", "Artist / album colour");
        obs_properties_add_color_alpha(props, "sub_outline_color", "Artist / album outline");
        borderWidth("sub_outline_width", "Artist / album outline width");

        obs_properties_add_color_alpha(props, "art_border_color", "Album art border");
        borderWidth("art_border_width", "Album art border width");

        obs_properties_add_color_alpha(props, "accent_color", "Progress line");
        obs_properties_add_color_alpha(props, "bar_track_color", "Progress line background");
        obs_properties_add_color_alpha(props, "bar_border_color", "Progress line border");
        borderWidth("bar_border_width", "Progress line border width");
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
