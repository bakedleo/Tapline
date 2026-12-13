/*
 * The "now playing" card of the Tapline Now Playing source, drawn with GDI+ (premultiplied BGRA).
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#pragma once
#define WIN32_LEAN_AND_MEAN
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <objidl.h>
#include <gdiplus.h>

#include <cstdint>
#include <memory>
#include <string>
#include <vector>

namespace tapline::overlay
{
    struct CardStyle
    {
        int width = 440;
        float fontSize = 22.f;        // the title's size in px; the card's height follows it
        std::wstring font = L"Segoe UI";
        bool bold = true;             // title weight
        int radius = 14;
        uint32_t background = 0xE0181818; // ARGB
        uint32_t text = 0xFFFFFFFF;
        uint32_t accent = 0xFF00A86B;     // the progress line's filled part
        uint32_t barTrack = 0x33FFFFFF;   // the progress line's background

        // the artist / album line (the title uses font, fontSize, text)
        std::wstring subFont = L"Segoe UI";
        float subFontSize = 18.f;
        uint32_t subText = 0xADFFFFFF;

        // outlines and borders (ARGB; width 0 = none)
        uint32_t titleOutline = 0xFF000000;
        float titleOutlineWidth = 1.f;
        uint32_t subOutline = 0xFF000000;
        float subOutlineWidth = 1.f;
        uint32_t border = 0xFF000000;       // around the background
        float borderWidth = 1.f;
        uint32_t artBorder = 0xFF000000;
        float artBorderWidth = 1.f;
        uint32_t barBorder = 0xFF000000;
        float barBorderWidth = 1.f;
        bool showArt = true;
        bool artRight = false;
        float backgroundOpacity = 1.f;   // the card's background (and its edge)
        float contentOpacity = 1.f;      // text, cover and progress line        // the cover on the right (the text on the left)
        bool showAlbum = false;
        bool showProgress = true;
    };

    struct CardContent
    {
        std::wstring title;
        std::wstring artist;
        std::wstring album;
        Gdiplus::Bitmap* art = nullptr; // not owned
        bool hasProgress = false;
        double progress = 0.0;          // 0..1
    };

    int CardHeight(const CardStyle& style);
    // the cover's size in px (the decoded cover is scaled to it once)
    int ArtSize(const CardStyle& style);
    // the width of the progress line in px (redraw when the filled part changes by a pixel)
    int ProgressWidth(const CardStyle& style);

    // draws the card at (0, 0) in a CardHeight() x style.width area of a premultiplied bitmap
    void DrawCard(Gdiplus::Graphics& g, const CardStyle& style, const CardContent& content);

    // the card as premultiplied BGRA rows (width * 4 bytes each)
    void RenderCard(const CardStyle& style, const CardContent& content, std::vector<uint8_t>& pixels, int& width, int& height);

    // a JPEG or PNG cover, scaled (cropped to a square) to size x size; nullptr if it can't be read
    std::unique_ptr<Gdiplus::Bitmap> DecodeArt(const uint8_t* data, size_t size, int px);

    std::wstring FromUtf8(const char* text);
}
