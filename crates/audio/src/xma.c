// Decodes a whole RIFF/WAVE (XMA1 payload) held in memory to interleaved 16-bit PCM with FFmpeg's `xma1`
// decoder, converting like the ffmpeg CLI does for `-f wav` (float to s16: round, clip).
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avutil.h>
#include <libavutil/mem.h>
#include <math.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>

struct mem { const uint8_t *p; size_t len, pos; };

static int rd(void *o, uint8_t *buf, int n) {
    struct mem *m = o;
    if (m->pos >= m->len) return AVERROR_EOF;
    size_t k = m->len - m->pos < (size_t)n ? m->len - m->pos : (size_t)n;
    memcpy(buf, m->p + m->pos, k);
    m->pos += k;
    return (int)k;
}

static int64_t sk(void *o, int64_t off, int whence) {
    struct mem *m = o;
    if (whence == AVSEEK_SIZE) return (int64_t)m->len;
    whence &= ~AVSEEK_FORCE;
    int64_t np = whence == SEEK_SET ? off : whence == SEEK_CUR ? (int64_t)m->pos + off : (int64_t)m->len + off;
    if (np < 0 || np > (int64_t)m->len) return -1;
    m->pos = (size_t)np;
    return np;
}

static int16_t cvt(double v) {
    double r = nearbyint(v * 32768.0);
    return r > 32767.0 ? 32767 : r < -32768.0 ? -32768 : (int16_t)r;
}

// Returns 0 on success; *out is malloc()ed (free with wn_xma_free).
int wn_xma_decode(const uint8_t *data, size_t len, int16_t **out, size_t *frames, int *rate, int *channels) {
    int ret = -1;
    av_log_set_level(AV_LOG_ERROR);
    struct mem m = { data, len, 0 };
    AVFormatContext *fc = NULL;
    AVCodecContext *cc = NULL;
    AVPacket *pk = av_packet_alloc();
    AVFrame *fr = av_frame_alloc();
    int16_t *buf = NULL;
    size_t cap = 0, n = 0;
    unsigned char *iob = av_malloc(4096);
    AVIOContext *io = iob ? avio_alloc_context(iob, 4096, 0, &m, rd, NULL, sk) : NULL;
    if (!pk || !fr || !io) goto end;
    fc = avformat_alloc_context();
    if (!fc) goto end;
    fc->pb = io;
    fc->flags |= AVFMT_FLAG_CUSTOM_IO;
    if (avformat_open_input(&fc, NULL, NULL, NULL) < 0) goto end;
    if (avformat_find_stream_info(fc, NULL) < 0) goto end;
    int si = av_find_best_stream(fc, AVMEDIA_TYPE_AUDIO, -1, -1, NULL, 0);
    if (si < 0) goto end;
    const AVCodec *codec = avcodec_find_decoder(fc->streams[si]->codecpar->codec_id);
    if (!codec) goto end;
    cc = avcodec_alloc_context3(codec);
    if (!cc || avcodec_parameters_to_context(cc, fc->streams[si]->codecpar) < 0 || avcodec_open2(cc, codec, NULL) < 0) goto end;
    int ch = cc->ch_layout.nb_channels;
    *rate = cc->sample_rate;
    *channels = ch;
    int eof = 0;
    while (!eof) {
        int r = av_read_frame(fc, pk);
        if (r < 0) { eof = 1; avcodec_send_packet(cc, NULL); }
        else if (pk->stream_index == si) { avcodec_send_packet(cc, pk); }
        av_packet_unref(pk);
        while (avcodec_receive_frame(cc, fr) >= 0) {
            size_t need = (n + (size_t)fr->nb_samples) * ch;
            if (need > cap) {
                cap = need * 2;
                int16_t *nb = realloc(buf, cap * sizeof *buf);
                if (!nb) goto end;
                buf = nb;
            }
            int planar = av_sample_fmt_is_planar(fr->format);
            for (int i = 0; i < fr->nb_samples; i++)
                for (int c = 0; c < ch; c++) {
                    const uint8_t *p = planar ? fr->extended_data[c] : fr->extended_data[0];
                    size_t ix = planar ? (size_t)i : (size_t)i * ch + c;
                    int16_t v;
                    switch (av_get_packed_sample_fmt(fr->format)) {
                    case AV_SAMPLE_FMT_FLT: v = cvt(((const float *)p)[ix]); break;
                    case AV_SAMPLE_FMT_DBL: v = cvt(((const double *)p)[ix]); break;
                    case AV_SAMPLE_FMT_S16: v = ((const int16_t *)p)[ix]; break;
                    case AV_SAMPLE_FMT_S32: v = (int16_t)(((const int32_t *)p)[ix] >> 16); break;
                    default: goto end;
                    }
                    buf[(n + (size_t)i) * ch + c] = v;
                }
            n += (size_t)fr->nb_samples;
        }
    }
    *out = buf;
    *frames = n;
    buf = NULL;
    ret = n ? 0 : -1;
end:
    free(buf);
    avcodec_free_context(&cc);
    if (fc) avformat_close_input(&fc);
    if (io) { av_freep(&io->buffer); avio_context_free(&io); } else av_free(iob);
    av_frame_free(&fr);
    av_packet_free(&pk);
    return ret;
}

void wn_xma_free(int16_t *p) { free(p); }
