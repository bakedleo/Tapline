// Runs the plugin (tapline-airplay.dll) against a fake obs.dll, with shared memory as the service writes it: picking a
// receiver, playing its audio, following the sender's volume, switching; when the "Now Playing" card shows, and
// pictures of it. See run.cmd.
#include "ring-writer.h"

extern "C" {
#include <obs-module.h>
}
#include "fakeobs.h"
#include "overlay-card.h"

#include <windows.h>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <string>
#include <thread>
#include <vector>
#include <filesystem>
#include <shlwapi.h>

#pragma comment(lib, "gdiplus.lib")

using namespace tapline::test;
using namespace std::chrono_literals;

static int failures = 0;
#define CHECK(cond, what) do { if (!(cond)) { std::printf("FAIL: %s\n", what); ++failures; } else { std::printf("ok: %s\n", what); } } while (0)

// a test cover: a gradient with a circle, as PNG bytes
static std::vector<uint8_t> MakeCover(Gdiplus::Color a, Gdiplus::Color b)
{
    using namespace Gdiplus;
    Bitmap bmp(600, 600, PixelFormat32bppARGB);
    {
        Graphics g(&bmp);
        g.SetSmoothingMode(SmoothingModeAntiAlias);
        LinearGradientBrush brush(Point(0, 0), Point(600, 600), a, b);
        g.FillRectangle(&brush, 0, 0, 600, 600);
        SolidBrush ring(Color(90, 255, 255, 255));
        g.FillEllipse(&ring, 150, 150, 300, 300);
        SolidBrush hole(Color(140, 0, 0, 0));
        g.FillEllipse(&hole, 270, 270, 60, 60);
    }
    IStream* stream = ::SHCreateMemStream(nullptr, 0);
    CLSID png;
    CLSIDFromString(L"{557CF406-1A04-11D3-9A73-0000F81EF32E}", &png);
    bmp.Save(stream, &png, nullptr);
    STATSTG st{};
    stream->Stat(&st, STATFLAG_NONAME);
    std::vector<uint8_t> bytes(static_cast<size_t>(st.cbSize.QuadPart));
    LARGE_INTEGER zero{};
    stream->Seek(zero, STREAM_SEEK_SET, nullptr);
    ULONG read = 0;
    stream->Read(bytes.data(), static_cast<ULONG>(bytes.size()), &read);
    stream->Release();
    return bytes;
}

// pictures of the card in many looks: previews\overlay-*.png (the first is in docs/images)
static void SavePreviews(const std::vector<uint8_t>& cover)
{
    using namespace tapline::overlay;
    std::filesystem::create_directories("previews");
    CLSID png;
    CLSIDFromString(L"{557CF406-1A04-11D3-9A73-0000F81EF32E}", &png);

    struct Variant { const wchar_t* file; CardStyle style; bool art; double progress; bool hasProgress; };
    CardStyle dark;
    CardStyle light;
    light.background = 0xF2FFFFFF;
    light.text = 0xFF1A1A1A;
    light.accent = 0xFFE0245E;
    CardStyle wide = dark;
    wide.width = 560;
    wide.fontSize = 26;
    wide.showAlbum = true;
    wide.radius = 28;
    CardStyle plain = dark;
    plain.showArt = false;
    plain.radius = 6;
    plain.background = 0xC0000000;
    CardStyle right = dark;
    right.artRight = true;
    right.radius = 40;
    CardStyle glass = dark;
    glass.backgroundOpacity = 0.45f;
    CardStyle outlined = dark;
    outlined.backgroundOpacity = 0.f;
    outlined.titleOutlineWidth = 2.f;
    outlined.subOutlineWidth = 2.f;
    outlined.subText = 0xFFFFFFFF;
    outlined.subFontSize = 20.f;
    outlined.artBorderWidth = 2.f;
    outlined.barBorderWidth = 1.f;
    CardStyle round = plain;
    round.radius = 44;
    const Variant variants[] = {
        { L"previews\\overlay-dark.png", dark, true, 0.42, true },
        { L"previews\\overlay-light.png", light, true, 0.7, true },
        { L"previews\\overlay-large-album.png", wide, true, 0.15, true },
        { L"previews\\overlay-no-art.png", plain, false, 0.0, false },
        { L"previews\\overlay-no-cover.png", dark, false, 0.55, true },
        { L"previews\\overlay-art-right.png", right, true, 0.6, true },
        { L"previews\\overlay-glass.png", glass, true, 0.5, true },
        { L"previews\\overlay-outlined.png", outlined, true, 0.5, true },
        { L"previews\\overlay-round-no-art.png", round, false, 0.35, true },
    };
    for (const auto& v : variants) {
        auto art = v.art ? DecodeArt(cover.data(), cover.size(), ArtSize(v.style)) : nullptr;
        CardContent c;
        c.title = L"Fields of Versailles";
        c.artist = L"Haute & Freddy";
        c.album = L"Dangerous Summer";
        c.art = art.get();
        c.hasProgress = v.hasProgress;
        c.progress = v.progress;
        const int w = v.style.width, h = CardHeight(v.style);
        // on a busy backdrop, as in a stream
        Gdiplus::Bitmap canvas(w + 48, h + 48, PixelFormat32bppARGB);
        {
            Gdiplus::Graphics g(&canvas);
            Gdiplus::LinearGradientBrush bg(Gdiplus::Point(0, 0), Gdiplus::Point(w + 48, h + 48), Gdiplus::Color(255, 70, 90, 140), Gdiplus::Color(255, 200, 120, 80));
            g.FillRectangle(&bg, 0, 0, w + 48, h + 48);
            Gdiplus::Bitmap card(w, h, PixelFormat32bppPARGB);
            {
                Gdiplus::Graphics cg(&card);
                cg.Clear(Gdiplus::Color(0, 0, 0, 0));
                DrawCard(cg, v.style, c);
            }
            g.DrawImage(&card, 24, 24, w, h);
        }
        canvas.Save(v.file, &png, nullptr);
    }
}

static int OverlayTest(const std::vector<uint8_t>& cover)
{
    fake_state* fake = fake_obs_state();
    const obs_source_info* overlay = nullptr;
    for (int i = 0; i < fake->sources; ++i) {
        auto* info = static_cast<const obs_source_info*>(fake->info[i]);
        if (std::string(info->id) == "tapline_now_playing")
            overlay = info;
    }
    CHECK(overlay != nullptr, "the Now Playing source is registered");
    if (!overlay)
        return 1;

    DirectoryWriter dir;
    dir.Set({ { "ccc", "Living room" } });
    SongWriter meta("ccc");

    std::atomic_bool stop{ false };
    std::thread beat([&] { while (!stop) { dir.Heartbeat(); meta.Heartbeat(); std::this_thread::sleep_for(100ms); } });

    obs_data* settings = fake_data_create();
    overlay->get_defaults(settings);
    void* source = overlay->create(settings, reinterpret_cast<obs_source_t*>(2));
    CHECK(overlay->get_width(source) == 440 && overlay->get_height(source) > 40, "default size");

    auto run = [&](double seconds) {
        for (double t = 0; t < seconds; t += 0.05) {
            overlay->video_tick(source, 0.05f);
            overlay->video_render(source, nullptr);
            std::this_thread::sleep_for(5ms);
        }
    };
    run(1.5);
    CHECK(fake->sprites_drawn == 0, "hidden while nothing plays");

    meta.SetTrack("Fields of Versailles", "Haute & Freddy", "Dangerous Summer");
    meta.SetArt(cover, "image/png");
    meta.SetProgress(true, 30000, 200000);
    run(1.0);
    CHECK(fake->textures_created >= 1 && fake->sprites_drawn > 0, "shown while playing");
    const long uploads = fake->texture_uploads;
    run(2.5);
    CHECK(fake->texture_uploads > uploads, "the progress line moves");

    meta.SetProgress(false, 33000, 200000);
    run(4.0);
    const long drawn = fake->sprites_drawn;
    run(0.5);
    CHECK(fake->sprites_drawn == drawn, "hidden again after playback stops");

    // "when the track changes": shown for the hold time, then hidden
    fake_data_set_string(settings, "show", "track");
    fake_data_set_int(settings, "hold_seconds", 2);
    overlay->update(source, settings);
    meta.SetProgress(true, 0, 180000);
    run(0.3);
    meta.SetTrack("Second Song", "Someone Else", "");
    run(1.0);
    const long drawnTrack = fake->sprites_drawn;
    CHECK(drawnTrack > drawn, "shown when the track changes");
    run(2.5);
    const long after = fake->sprites_drawn;
    run(0.5);
    CHECK(fake->sprites_drawn == after, "hidden after the hold time");

    // the same track from the start again: shown as for a new track
    meta.SetProgress(true, 60000, 180000);
    run(6.5);
    const long beforeRestart = fake->sprites_drawn;
    run(0.3);
    CHECK(fake->sprites_drawn == beforeRestart, "hidden before the restart");
    meta.SetProgress(true, 0, 180000);
    run(4.0);
    CHECK(fake->sprites_drawn > beforeRestart, "shown when the track starts again");
    run(2.5);

    // the next song starts before its title comes: the card must not show the last song's title
    const long beforeNext = fake->sprites_drawn;
    meta.SetProgress(false, 179000, 180000);
    run(0.2);
    meta.SetProgress(true, 0, 240000);
    run(4.5);
    CHECK(fake->sprites_drawn == beforeNext, "the last song isn't shown for the next one");
    meta.SetTrack("Next Song", "Someone Else", "");
    run(1.0);
    CHECK(fake->sprites_drawn > beforeNext, "shown when the next song's title comes");
    run(2.5);

    // a chat bot asks (!song): shown in "only on !song" mode
    fake_data_set_string(settings, "show", "request");
    overlay->update(source, settings);
    run(0.5);
    const long beforeAsk = fake->sprites_drawn;
    run(0.3);
    CHECK(fake->sprites_drawn == beforeAsk, "hidden until asked");
    meta.RequestShow();
    run(1.0);
    CHECK(fake->sprites_drawn > beforeAsk, "shown when a chat bot asks");
    run(2.5);

    // both: track changes and chat bot requests
    fake_data_set_string(settings, "show", "track_request");
    overlay->update(source, settings);
    run(0.5);
    const long beforeBoth = fake->sprites_drawn;
    run(0.3);
    CHECK(fake->sprites_drawn == beforeBoth, "combined: hidden until something happens");
    meta.RequestShow();
    run(1.0);
    CHECK(fake->sprites_drawn > beforeBoth, "combined: shown when a chat bot asks");
    run(2.5);
    const long afterAsk = fake->sprites_drawn;
    meta.SetTrack("Third Song", "Someone Else", "");
    run(1.0);
    CHECK(fake->sprites_drawn > afterAsk, "combined: shown when the track changes");
    run(2.5);

    fake_data_set_string(settings, "show", "request");
    overlay->update(source, settings);

    // margins: the source grows by them; slides draw the part inside the source
    fake_data_set_int(settings, "margin_top", 30);
    fake_data_set_int(settings, "margin_left", 20);
    fake_data_set_int(settings, "margin_bottom", 10);
    fake_data_set_string(settings, "anim_in", "slide_up");
    overlay->update(source, settings);
    CHECK(overlay->get_width(source) == 460, "margins widen the source");
    meta.RequestShow();
    run(1.0);
    CHECK(fake->sprites_drawn > beforeAsk, "slides in with margins");

    fake_data_set_string(settings, "show", "always");
    overlay->update(source, settings);
    run(1.0);
    CHECK(fake->sprites_drawn > after, "always shown");

    overlay->get_properties(source);
    std::string texts = fake->texts;
    CHECK(texts.find("item:Living room") != std::string::npos && texts.find("anim_in") != std::string::npos, "overlay properties");

    overlay->destroy(source);
    stop = true;
    beat.join();
    return 0;
}

int main()
{
    Gdiplus::GdiplusStartupInput gdiplusInput;
    ULONG_PTR gdiplusToken = 0;
    Gdiplus::GdiplusStartup(&gdiplusToken, &gdiplusInput, nullptr);
    // the plugin looks for the service first
    if (const HANDLE service = ::OpenFileMappingW(FILE_MAP_READ, FALSE, TAPLINE_DIR_NAME_GLOBAL)) {
        ::CloseHandle(service);
        std::puts("Tapline's service runs on this PC: the plugin would use its receivers. Stop it first.");
        return 1;
    }
    DirectoryWriter dir;
    auto one = std::make_shared<RingWriter>("aaa");
    auto two = std::make_shared<RingWriter>("bbb");
    dir.Set({ { "aaa", "One" }, { "bbb", "Two" } });
    one->SetFlags(TAPLINE_FLAG_FEED_ENABLED);
    two->SetFlags(TAPLINE_FLAG_FEED_ENABLED | TAPLINE_FLAG_SESSION);
    two->SetSenderGain(0.25f);

    // the service side: heartbeats, and 48 kHz audio on "Two" only (due 50 ms ahead)
    std::atomic_bool stop{ false };
    std::atomic<RingWriter*> playing{ two.get() };
    std::thread service([&] {
        std::vector<float> pcm(480 * 2, 0.1f);
        while (!stop) {
            dir.Heartbeat();
            one->Heartbeat();
            two->Heartbeat();
            playing.load()->Write(pcm, 48000, SteadyNowNs() + 50'000'000);
            std::this_thread::sleep_for(10ms);
        }
    });

    HMODULE plugin = ::LoadLibraryW(L"tapline-airplay.dll");
    CHECK(plugin != nullptr, "plugin loads");
    if (!plugin) { stop = true; service.join(); return 1; }
    auto load = reinterpret_cast<bool (*)()>(::GetProcAddress(plugin, "obs_module_load"));
    CHECK(load && load(), "obs_module_load");
    fake_state* fake = fake_obs_state();
    auto* info = static_cast<const obs_source_info*>(fake->info[0]);
    CHECK(info && info->create && info->get_properties && info->update, "source registered");

    obs_data* settings = fake_data_create();
    info->get_defaults(settings);
    fake_data_set_string(settings, "receiver", "bbb");
    fake_data_set_int(settings, "follow_volume", 1);
    void* source = info->create(settings, reinterpret_cast<obs_source_t*>(1));

    std::this_thread::sleep_for(1500ms);
    const int64_t framesTwo = fake->frames;
    CHECK(framesTwo > 48000 / 2, "audio of the picked receiver reaches OBS");
    CHECK(std::fabs(fake->volume - 0.25f) < 0.001f, "the fader follows the sender's volume");
    two->SetSenderGain(0.5f);
    std::this_thread::sleep_for(200ms);
    CHECK(std::fabs(fake->volume - 0.5f) < 0.001f, "the fader follows a volume change");

    // following moved the fader: not reported as a user move; a user move is (for "OBS fader sets the AirPlay volume")
    uint32_t faderSeq = 0;
    float faderGain = 0.f;
    two->TakeFader(faderSeq, faderGain);
    const uint32_t seqBefore = faderSeq;
    std::this_thread::sleep_for(200ms);
    CHECK(!two->TakeFader(faderSeq, faderGain), "following the sender is not a fader move");
    fake->volume = 0.3f;   // the user drags the fader
    std::this_thread::sleep_for(300ms);
    CHECK(two->TakeFader(faderSeq, faderGain) && std::fabs(faderGain - 0.3f) < 0.001f && faderSeq != seqBefore, "a user fader move reaches the service");
    two->SetSenderGain(0.3f);   // the sender follows; the fader stays
    std::this_thread::sleep_for(300ms);
    CHECK(!two->TakeFader(faderSeq, faderGain), "the sender's echo is not a new fader move");

    info->get_properties(source);
    std::string texts = fake->texts;
    std::printf("--- properties\n%s---\n", texts.c_str());
    CHECK(texts.find("item:One") != std::string::npos && texts.find("item:Two") != std::string::npos, "the list has both receivers");
    CHECK(texts.find("Receiving AirPlay audio from \"Two\"") != std::string::npos, "the status names the receiver");
    CHECK(fake->property_refreshes > 0, "the properties refresh when the state changes");

    // switch to "One", which gets no audio: nothing more arrives
    fake_data_set_string(settings, "receiver", "aaa");
    info->update(source, settings);
    std::this_thread::sleep_for(500ms);
    const int64_t afterSwitch = fake->frames;
    std::this_thread::sleep_for(500ms);
    CHECK(fake->frames == afterSwitch, "after switching, the other receiver's audio stops");
    playing = one.get();
    std::this_thread::sleep_for(1000ms);
    CHECK(fake->frames > afterSwitch + 48000 / 4, "audio of the newly picked receiver arrives");

    // the picked receiver is removed in the app
    dir.Set({ { "bbb", "Two" } });
    std::this_thread::sleep_for(500ms);
    info->get_properties(source);
    texts = fake->texts;
    CHECK(texts.find("was removed") != std::string::npos && texts.find("(removed receiver)") != std::string::npos, "a removed receiver is reported");

    info->destroy(source);
    stop = true;
    service.join();

    const auto cover = MakeCover(Gdiplus::Color(255, 230, 80, 120), Gdiplus::Color(255, 40, 60, 160));
    OverlayTest(cover);
    SavePreviews(cover);
    std::printf("%s (%d failures)\n", failures ? "FAILED" : "PASSED", failures);
    return failures ? 1 : 0;
}
