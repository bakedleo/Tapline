/*
 * The "now playing" card: see overlay-card.h.
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#include "overlay-card.h"

#include <shlwapi.h>
#include <algorithm>
#include <cmath>
#include <cstring>

#pragma comment(lib, "gdiplus.lib")
#pragma comment(lib, "shlwapi.lib")

using namespace Gdiplus;

namespace tapline::overlay
{
    namespace
    {
        struct Layout
        {
            float pad, art, gap, titleSize, subSize, lineGap, barHeight;
        };

        Layout LayoutFor(const CardStyle& s)
        {
            const float fs = std::clamp(s.fontSize, 10.f, 96.f);
            Layout l{};
            l.pad = std::round(fs * 0.62f);
            l.art = std::round(fs * 3.0f);
            l.gap = std::round(fs * 0.62f);
            l.titleSize = fs;
            l.subSize = std::round(fs * 0.8f);
            l.lineGap = std::round(fs * 0.18f);
            l.barHeight = std::max(2.f, std::round(fs * 0.16f));
            return l;
        }

        Color Argb(uint32_t c, float alpha = 1.f)
        {
            const auto a = static_cast<BYTE>(std::clamp(((c >> 24) & 0xFF) * alpha, 0.f, 255.f));
            return Color(a, (c >> 16) & 0xFF, (c >> 8) & 0xFF, c & 0xFF);
        }

        void RoundRect(GraphicsPath& path, RectF r, float radius)
        {
            radius = std::min({ radius, r.Width / 2, r.Height / 2 });

            if (radius <= 0.5f)
            {
                path.AddRectangle(r);
                return;
            }
            const float d = radius * 2;
            path.AddArc(r.X, r.Y, d, d, 180, 90);
            path.AddArc(r.X + r.Width - d, r.Y, d, d, 270, 90);
            path.AddArc(r.X + r.Width - d, r.Y + r.Height - d, d, d, 0, 90);
            path.AddArc(r.X, r.Y + r.Height - d, d, d, 90, 90);
            path.CloseFigure();
        }

        std::unique_ptr<Font> MakeFont(const std::wstring& face, float px, bool bold)
        {
            // a "Semibold" face reads nicer than bold where Windows has one (Segoe UI Semibold)
            if (bold)
            {
                FontFamily semi((face + L" Semibold").c_str());

                if (semi.GetLastStatus() == Ok && semi.IsStyleAvailable(FontStyleRegular))
                {
                    return std::make_unique<Font>(&semi, px, FontStyleRegular, UnitPixel);
                }
            }
            FontFamily family(face.c_str());

            if (family.GetLastStatus() != Ok)
            {
                FontFamily fallback(L"Segoe UI");
                return std::make_unique<Font>(&fallback, px, bold ? FontStyleBold : FontStyleRegular, UnitPixel);
            }
            return std::make_unique<Font>(&family, px, bold ? FontStyleBold : FontStyleRegular, UnitPixel);
        }

        // where the cover, the text and the progress line go across the card
        struct Columns
        {
            float artX, textX, textW, barX, barW;
        };

        Columns ColumnsFor(const CardStyle& s, const Layout& l)
        {
            const float w = static_cast<float>(s.width);
            Columns c{};
            const float artW = s.showArt ? l.art + l.gap : 0.f;
            c.artX = s.artRight ? w - l.pad - l.art : l.pad;
            c.textX = l.pad + (s.showArt && !s.artRight ? artW : 0.f);
            c.textW = std::max(1.f, w - 2 * l.pad - artW);

            // a big corner radius curves into the card's sides: the line keeps clear of it at the ends next to an edge
            const float inset = std::max(0.f, static_cast<float>(s.radius) - l.pad) * 0.75f;
            const bool leftEdge = !s.showArt || s.artRight;
            const bool rightEdge = !s.showArt || !s.artRight;
            c.barX = c.textX + (leftEdge ? inset : 0.f);
            c.barW = std::max(0.f, c.textW - (leftEdge ? inset : 0.f) - (rightEdge ? inset : 0.f));
            return c;
        }

        float LineHeight(const Font& font)
        {
            return std::ceil(font.GetSize() * 1.32f);
        }
    }

    std::wstring FromUtf8(const char* text)
    {
        if (!text || !*text)
        {
            return {};
        }
        const int n = ::MultiByteToWideChar(CP_UTF8, 0, text, -1, nullptr, 0);
        std::wstring out(n > 0 ? n - 1 : 0, L'\0');

        if (n > 1)
        {
            ::MultiByteToWideChar(CP_UTF8, 0, text, -1, out.data(), n);
        }
        return out;
    }

    int CardHeight(const CardStyle& style)
    {
        const Layout l = LayoutFor(style);
        return static_cast<int>(l.pad * 2 + l.art);
    }

    int ArtSize(const CardStyle& style)
    {
        return static_cast<int>(LayoutFor(style).art);
    }

    int ProgressWidth(const CardStyle& style)
    {
        const Layout l = LayoutFor(style);
        return static_cast<int>(ColumnsFor(style, l).barW);
    }

    void DrawCard(Graphics& g, const CardStyle& s, const CardContent& c)
    {
        const Layout l = LayoutFor(s);
        const float w = static_cast<float>(s.width);
        const float h = static_cast<float>(CardHeight(s));

        g.SetSmoothingMode(SmoothingModeAntiAlias);
        g.SetPixelOffsetMode(PixelOffsetModeHalf);
        g.SetInterpolationMode(InterpolationModeHighQualityBicubic);
        g.SetTextRenderingHint(TextRenderingHintAntiAliasGridFit);
        g.SetCompositingQuality(CompositingQualityHighQuality);

        // the card, with a faint light edge
        {
            GraphicsPath card;
            RoundRect(card, RectF(0.5f, 0.5f, w - 1.f, h - 1.f), static_cast<float>(s.radius));
            SolidBrush bg(Argb(s.background, s.backgroundOpacity));
            g.FillPath(&bg, &card);
            Pen edge(Color(static_cast<BYTE>(std::min(255.f, ((s.background >> 24) & 0xFF) * 0.10f * s.backgroundOpacity)), 255, 255, 255), 1.f);
            g.DrawPath(&edge, &card);
        }

        const Columns cols = ColumnsFor(s, l);
        const float x = cols.textX;

        if (s.showArt)
        {
            const RectF artRect(cols.artX, l.pad, l.art, l.art);
            GraphicsPath clip;
            RoundRect(clip, artRect, std::max(2.f, s.radius * 0.6f));

            if (c.art)
            {
                g.SetClip(&clip);

                if (s.contentOpacity < 0.999f)
                {
                    ColorMatrix fade = { { { 1, 0, 0, 0, 0 }, { 0, 1, 0, 0, 0 }, { 0, 0, 1, 0, 0 }, { 0, 0, 0, s.contentOpacity, 0 }, { 0, 0, 0, 0, 1 } } };
                    ImageAttributes attributes;
                    attributes.SetColorMatrix(&fade);
                    g.DrawImage(c.art, artRect, 0, 0, static_cast<REAL>(c.art->GetWidth()), static_cast<REAL>(c.art->GetHeight()), UnitPixel, &attributes);
                }
                else
                {
                    g.DrawImage(c.art, artRect);
                }
                g.ResetClip();
            }
            else
            {
                // no cover: a soft tile with a note
                SolidBrush tile(Argb(s.text, 0.10f * s.contentOpacity));
                g.FillPath(&tile, &clip);
                auto noteFont = MakeFont(L"Segoe UI Symbol", l.art * 0.42f, false);
                SolidBrush note(Argb(s.text, 0.55f * s.contentOpacity));
                StringFormat center;
                center.SetAlignment(StringAlignmentCenter);
                center.SetLineAlignment(StringAlignmentCenter);
                g.DrawString(L"♪", -1, noteFont.get(), artRect, &center, &note);
            }
        }
        const float textWidth = cols.textW;

        auto titleFont = MakeFont(s.font, l.titleSize, s.bold);
        auto subFont = MakeFont(s.font, l.subSize, false);
        const float titleH = LineHeight(*titleFont);
        const float subH = LineHeight(*subFont);

        std::wstring sub = c.artist;

        if (s.showAlbum && !c.album.empty())
        {
            sub += sub.empty() ? c.album : L" · " + c.album;
        }
        const bool hasSub = !sub.empty();
        const bool bar = s.showProgress && c.hasProgress;
        const float blockH = titleH + (hasSub ? subH : 0.f) + (bar ? l.lineGap * 2.5f + l.barHeight : 0.f);
        float y = std::round((h - blockH) / 2.f);

        StringFormat line;
        line.SetFormatFlags(StringFormatFlagsNoWrap);
        line.SetTrimming(StringTrimmingEllipsisCharacter);

        SolidBrush text(Argb(s.text, s.contentOpacity));
        SolidBrush secondary(Argb(s.text, 0.68f * s.contentOpacity));
        g.DrawString(c.title.empty() ? L"Not playing" : c.title.c_str(), -1, titleFont.get(), RectF(x - 1.f, y, textWidth + 2.f, titleH), &line, &text);
        y += titleH;

        if (hasSub)
        {
            g.DrawString(sub.c_str(), -1, subFont.get(), RectF(x - 1.f, y, textWidth + 2.f, subH), &line, &secondary);
            y += subH;
        }
        if (bar)
        {
            y += l.lineGap * 2.5f;
            const float barW = std::floor(cols.barW);
            const float barX = cols.barX;
            GraphicsPath track;
            RoundRect(track, RectF(barX, y, barW, l.barHeight), l.barHeight / 2);
            SolidBrush trackBrush(Argb(s.text, 0.20f * s.contentOpacity));
            g.FillPath(&trackBrush, &track);

            const float filled = std::round(barW * static_cast<float>(std::clamp(c.progress, 0.0, 1.0)));

            if (filled >= 1.f)
            {
                GraphicsPath fill;
                RoundRect(fill, RectF(barX, y, std::max(filled, l.barHeight), l.barHeight), l.barHeight / 2);
                SolidBrush accent(Argb(s.accent, s.contentOpacity));
                g.FillPath(&accent, &fill);
            }
        }
    }

    void RenderCard(const CardStyle& style, const CardContent& content, std::vector<uint8_t>& pixels, int& width, int& height)
    {
        width = std::max(1, style.width);
        height = std::max(1, CardHeight(style));
        Bitmap bitmap(width, height, PixelFormat32bppPARGB);
        {
            Graphics g(&bitmap);
            g.Clear(Color(0, 0, 0, 0));
            DrawCard(g, style, content);
        }
        pixels.assign(static_cast<size_t>(width) * height * 4, 0);
        BitmapData data{};
        Rect all(0, 0, width, height);

        if (bitmap.LockBits(&all, ImageLockModeRead, PixelFormat32bppPARGB, &data) == Ok)
        {
            for (int row = 0; row < height; ++row)
            {
                std::memcpy(pixels.data() + static_cast<size_t>(row) * width * 4,
                    static_cast<const uint8_t*>(data.Scan0) + static_cast<ptrdiff_t>(row) * data.Stride, static_cast<size_t>(width) * 4);
            }
            bitmap.UnlockBits(&data);
        }
    }

    std::unique_ptr<Bitmap> DecodeArt(const uint8_t* data, size_t size, int px)
    {
        if (!data || size == 0 || px <= 0)
        {
            return nullptr;
        }
        IStream* stream = ::SHCreateMemStream(data, static_cast<UINT>(size));

        if (!stream)
        {
            return nullptr;
        }
        std::unique_ptr<Bitmap> decoded(Bitmap::FromStream(stream));
        stream->Release();

        if (!decoded || decoded->GetLastStatus() != Ok || decoded->GetWidth() == 0 || decoded->GetHeight() == 0)
        {
            return nullptr;
        }
        // the centre square, scaled once to the size it is drawn at
        const int sw = static_cast<int>(decoded->GetWidth());
        const int sh = static_cast<int>(decoded->GetHeight());
        const int side = std::min(sw, sh);
        auto scaled = std::make_unique<Bitmap>(px, px, PixelFormat32bppPARGB);
        Graphics g(scaled.get());
        g.SetInterpolationMode(InterpolationModeHighQualityBicubic);
        g.SetPixelOffsetMode(PixelOffsetModeHalf);
        g.DrawImage(decoded.get(), Rect(0, 0, px, px), (sw - side) / 2, (sh - side) / 2, side, side, UnitPixel);
        return scaled;
    }
}
