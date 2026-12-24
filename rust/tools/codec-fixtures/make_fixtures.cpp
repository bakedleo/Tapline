// Makes the reference audio for the decoder tests: frames from FFmpeg's encoders and what
// FFmpeg's decoders (used by the C++ engine) make of them. Only needed to regenerate the files in
// engine/tests/data; see build.ps1 next to this file.
//
// File layout (little endian): rate, bits, frames per packet, packet count, then for each packet
// its length and bytes, then the decoded interleaved stereo samples (count, i32 for ALAC in the
// stream's depth, f32 for AAC).
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <random>
#include <string>
#include <vector>
extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/channel_layout.h>
#include <libavutil/frame.h>
#include <libavutil/opt.h>
}

static void put32(FILE* f, uint32_t v) { fwrite(&v, 4, 1, f); }

static bool make(const char* path, AVCodecID id, AVSampleFormat fmt, int rate, int bits, int count)
{
    const AVCodec* codec = avcodec_find_encoder(id);
    AVCodecContext* enc = avcodec_alloc_context3(codec);
    enc->sample_rate = rate;
    enc->sample_fmt = fmt;
    enc->bits_per_raw_sample = bits;
    enc->bit_rate = 256000;
    av_channel_layout_default(&enc->ch_layout, 2);
    if (avcodec_open2(enc, codec, nullptr) < 0) return false;

    AVFrame* frame = av_frame_alloc();
    AVPacket* packet = av_packet_alloc();
    frame->nb_samples = enc->frame_size;
    frame->format = fmt;
    frame->sample_rate = rate;
    av_channel_layout_copy(&frame->ch_layout, &enc->ch_layout);
    if (av_frame_get_buffer(frame, 0) < 0) return false;

    std::mt19937 rng(7);
    std::vector<std::vector<uint8_t>> packets;
    const auto drain = [&] {
        while (avcodec_receive_packet(enc, packet) == 0) {
            packets.emplace_back(packet->data, packet->data + packet->size);
            av_packet_unref(packet);
        }
    };
    int64_t n = 0;
    for (int k = 0; k < count; ++k) {
        av_frame_make_writable(frame);
        const bool silent = k % 5 == 2;
        const bool loud = k % 5 == 4;   // noise: doesn't compress
        for (int i = 0; i < enc->frame_size; ++i, ++n) {
            const double t = double(n) / rate;
            for (int c = 0; c < 2; ++c) {
                double x = 0.37 * sin(2 * 3.14159265358979 * (c ? 660 : 440) * t) + (int(rng() % 512) - 256) / 32768.;
                if (loud) x = (int(rng() % 65536) - 32768) / 32768.;
                if (silent) x = 0;
                if (fmt == AV_SAMPLE_FMT_S16P) ((int16_t*)frame->data[c])[i] = int16_t(x * 32767);
                else if (fmt == AV_SAMPLE_FMT_S32P) ((int32_t*)frame->data[c])[i] = int32_t(x * 8388607) * 256;
                else ((float*)frame->data[c])[i] = float(x * 0.8);
            }
        }
        frame->pts = n - enc->frame_size;
        if (avcodec_send_frame(enc, frame) < 0) return false;
        drain();
    }
    avcodec_send_frame(enc, nullptr);
    drain();

    AVCodecContext* dec = avcodec_alloc_context3(avcodec_find_decoder(id));
    dec->extradata = (uint8_t*)av_mallocz(enc->extradata_size + AV_INPUT_BUFFER_PADDING_SIZE);
    memcpy(dec->extradata, enc->extradata, enc->extradata_size);
    dec->extradata_size = enc->extradata_size;
    dec->sample_rate = rate;
    av_channel_layout_default(&dec->ch_layout, 2);
    if (avcodec_open2(dec, dec->codec ? dec->codec : avcodec_find_decoder(id), nullptr) < 0) return false;

    FILE* f = fopen(path, "wb");
    if (!f) return false;
    put32(f, rate); put32(f, bits); put32(f, enc->frame_size); put32(f, uint32_t(packets.size()));
    std::vector<uint32_t> pcm;
    for (auto& p : packets) {
        put32(f, uint32_t(p.size()));
        fwrite(p.data(), 1, p.size(), f);
        av_new_packet(packet, int(p.size()));
        memcpy(packet->data, p.data(), p.size());
        if (avcodec_send_packet(dec, packet) < 0) return false;
        av_packet_unref(packet);
        AVFrame* out = av_frame_alloc();
        while (avcodec_receive_frame(dec, out) == 0)
            for (int i = 0; i < out->nb_samples; ++i)
                for (int c = 0; c < 2; ++c) {
                    uint32_t v;
                    if (out->format == AV_SAMPLE_FMT_S16P) v = uint32_t(int32_t(((int16_t*)out->data[c])[i]));
                    else if (out->format == AV_SAMPLE_FMT_S32P) v = uint32_t(((int32_t*)out->data[c])[i] >> 8);
                    else memcpy(&v, (float*)out->data[c] + i, 4);
                    pcm.push_back(v);
                }
        av_frame_free(&out);
    }
    put32(f, uint32_t(pcm.size()));
    fwrite(pcm.data(), 4, pcm.size(), f);
    fclose(f);
    printf("%s: %zu packets, %zu samples, frame %d\n", path, packets.size(), pcm.size(), enc->frame_size);
    return true;
}

int main(int argc, char** argv)
{
    if (argc < 2) return 2;
    const std::string dir = std::string(argv[1]) + "/";
    return make((dir + "alac16.bin").c_str(), AV_CODEC_ID_ALAC, AV_SAMPLE_FMT_S16P, 44100, 16, 6)
        && make((dir + "alac24.bin").c_str(), AV_CODEC_ID_ALAC, AV_SAMPLE_FMT_S32P, 48000, 24, 6)
        && make((dir + "aac44.bin").c_str(), AV_CODEC_ID_AAC, AV_SAMPLE_FMT_FLTP, 44100, 16, 20)
        && make((dir + "aac48.bin").c_str(), AV_CODEC_ID_AAC, AV_SAMPLE_FMT_FLTP, 48000, 16, 20) ? 0 : 1;
}
