// Packet-by-packet XMA2 decoding for the console's XMA hardware contexts: one decoder per context, fed
// with 2048-byte packets, returning float planar frames converted to interleaved 16-bit.
#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/mem.h>
#include <math.h>
#include <stdint.h>
#include <string.h>
#include <stdlib.h>

struct wn_xma2 { AVCodecContext *cc; AVPacket *pk; AVFrame *fr; int ch; };

void *wn_xma2_open(int channels, int rate) {
    const AVCodec *codec = avcodec_find_decoder_by_name("xma2");
    if (!codec) return NULL;
    struct wn_xma2 *x = calloc(1, sizeof *x);
    if (!x) return NULL;
    x->cc = avcodec_alloc_context3(codec);
    x->pk = av_packet_alloc();
    x->fr = av_frame_alloc();
    if (!x->cc || !x->pk || !x->fr) goto fail;
    uint8_t *ex = av_mallocz(34 + AV_INPUT_BUFFER_PADDING_SIZE);
    if (!ex) goto fail;
    ex[0] = 1; // one stream (little-endian 16-bit)
    ex[2] = channels == 2 ? 3 : 4; // channel mask: front L+R, or front centre
    x->cc->extradata = ex;
    x->cc->extradata_size = 34;
    x->cc->sample_rate = rate;
    av_channel_layout_default(&x->cc->ch_layout, channels);
    if (avcodec_open2(x->cc, codec, NULL) < 0) goto fail;
    x->ch = x->cc->ch_layout.nb_channels;
    return x;
fail:
    avcodec_free_context(&x->cc);
    av_packet_free(&x->pk);
    av_frame_free(&x->fr);
    free(x);
    return NULL;
}

// Decodes one packet; writes interleaved s16 to `out` (capacity `cap` samples in total). Returns the number
// of sample frames (per channel), or -1 on error.
int wn_xma2_packet(void *h, const uint8_t *data, int len, int16_t *out, int cap) {
    struct wn_xma2 *x = h;
    if (av_new_packet(x->pk, len) < 0) return -1;
    memcpy(x->pk->data, data, len);
    int r = avcodec_send_packet(x->cc, x->pk);
    av_packet_unref(x->pk);
    if (r < 0 && r != AVERROR(EAGAIN)) return -1;
    int n = 0;
    while (avcodec_receive_frame(x->cc, x->fr) >= 0) {
        int ch = x->ch;
        if ((n + x->fr->nb_samples) * ch > cap) break;
        for (int i = 0; i < x->fr->nb_samples; i++)
            for (int c = 0; c < ch; c++) {
                double v;
                if (x->fr->format == AV_SAMPLE_FMT_FLTP) v = ((const float *)x->fr->extended_data[c])[i];
                else if (x->fr->format == AV_SAMPLE_FMT_FLT) v = ((const float *)x->fr->extended_data[0])[i * ch + c];
                else v = 0;
                double s = nearbyint(v * 32767.0);
                out[(size_t)(n + i) * ch + c] = s > 32767 ? 32767 : s < -32768 ? -32768 : (int16_t)s;
            }
        n += x->fr->nb_samples;
    }
    return n;
}

void wn_xma2_flush(void *h) { avcodec_flush_buffers(((struct wn_xma2 *)h)->cc); }

void wn_xma2_close(void *h) {
    struct wn_xma2 *x = h;
    if (!x) return;
    avcodec_free_context(&x->cc);
    av_packet_free(&x->pk);
    av_frame_free(&x->fr);
    free(x);
}
