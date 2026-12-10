// Converting a file the TV cannot play as it is (PROTOCOL.md 4b, "What the TV cannot play"): reads what is in it
// (luch_conv_probe), finds its keyframes (luch_conv_keys), and makes fMP4 pieces of an HLS playlist one at a time
// from any point (luch_conv_*): the streams copied, the sound converted (AAC, AC-3), or the picture decoded, scaled
// and encoded again by the encoder named (VA-API, NVENC, VideoToolbox, Media Foundation, x264). Each piece's times
// are the file's own (fragments marked discontinuous, so tfdt is absolute), which is what lets a player seek to a
// piece made by a later run. The same file builds into luchd, Luch for Mac and luch-win.
// SPDX-License-Identifier: GPL-3.0-or-later
#include "conv.h"

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/audio_fifo.h>
#include <libavutil/channel_layout.h>
#include <libavutil/hwcontext.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void say(char *err, size_t n, const char *what, int r) {
    char e[128] = "";
    if (r < 0) av_strerror(r, e, sizeof e);
    snprintf(err, n, "%s%s%s", what, r < 0 ? ": " : "", e);
}

static void copy_str(char *dst, size_t n, const char *s) { snprintf(dst, n, "%s", s ? s : ""); }

// copy_str for UTF-8 text: one cut short ends at a whole character.
static void copy_utf8(char *dst, size_t n, const char *s) {
    copy_str(dst, n, s);
    size_t len = strlen(dst);
    if (!s || len == strlen(s)) return;
    size_t at = len;
    while (at > 0 && ((unsigned char)dst[at - 1] & 0xC0) == 0x80) at--;  // back over continuation bytes
    if (at > 0 && ((unsigned char)dst[at - 1] & 0x80)) {
        unsigned char lead = (unsigned char)dst[at - 1];
        size_t need = lead >= 0xF0 ? 4 : lead >= 0xE0 ? 3 : 2;
        if (len - (at - 1) < need) at--;  // the last character is not whole: left out
        else at = len;
    }
    dst[at] = 0;
}

// ---------------------------------------------------------------------------------------------------------------
// What is in a file.

static const char *video_mime(enum AVCodecID id) {
    switch (id) {
    case AV_CODEC_ID_H264: return "video/avc";
    case AV_CODEC_ID_HEVC: return "video/hevc";
    case AV_CODEC_ID_AV1: return "video/av01";
    case AV_CODEC_ID_VP9: return "video/x-vnd.on2.vp9";
    case AV_CODEC_ID_VP8: return "video/x-vnd.on2.vp8";
    case AV_CODEC_ID_MPEG2VIDEO: return "video/mpeg2";
    case AV_CODEC_ID_MPEG4: return "video/mp4v-es";
    case AV_CODEC_ID_VC1: case AV_CODEC_ID_WMV3: return "video/wvc1";
    case AV_CODEC_ID_MJPEG: return "video/mjpeg";
    default: return NULL;
    }
}

static const char *sound_mime(const AVCodecParameters *p) {
    switch (p->codec_id) {
    case AV_CODEC_ID_AAC: return "audio/mp4a-latm";
    case AV_CODEC_ID_AC3: return "audio/ac3";
    case AV_CODEC_ID_EAC3: return "audio/eac3";
    case AV_CODEC_ID_DTS: return p->profile == AV_PROFILE_DTS_HD_MA || p->profile == AV_PROFILE_DTS_HD_HRA ||
                                         p->profile == AV_PROFILE_DTS_HD_MA_X || p->profile == AV_PROFILE_DTS_HD_MA_X_IMAX
                                     ? "audio/vnd.dts.hd" : "audio/vnd.dts";
    case AV_CODEC_ID_TRUEHD: return "audio/true-hd";
    case AV_CODEC_ID_MP3: return "audio/mpeg";
    case AV_CODEC_ID_MP2: return "audio/mpeg-L2";
    case AV_CODEC_ID_OPUS: return "audio/opus";
    case AV_CODEC_ID_VORBIS: return "audio/vorbis";
    case AV_CODEC_ID_FLAC: return "audio/flac";
    case AV_CODEC_ID_ALAC: return "audio/alac";
    case AV_CODEC_ID_AC4: return "audio/ac4";
    default:
        if (p->codec_id >= AV_CODEC_ID_PCM_S16LE && p->codec_id < AV_CODEC_ID_ADPCM_IMA_QT) return "audio/raw";
        return NULL;
    }
}

// hw.play's names of profiles: baseline, main, high, high10, high422, high444 (H.264); main, main10, rext (HEVC);
// main, high, professional (AV1); 0..3 (VP9).
static void profile_name(const AVCodecParameters *p, char *out, size_t n) {
    const char *s = "";
    switch (p->codec_id) {
    case AV_CODEC_ID_H264:
        switch (p->profile) {
        case AV_PROFILE_H264_BASELINE: case AV_PROFILE_H264_CONSTRAINED_BASELINE: s = "baseline"; break;
        case AV_PROFILE_H264_MAIN: s = "main"; break;
        case AV_PROFILE_H264_HIGH: s = "high"; break;
        case AV_PROFILE_H264_HIGH_10: case AV_PROFILE_H264_HIGH_10_INTRA: s = "high10"; break;
        case AV_PROFILE_H264_HIGH_422: case AV_PROFILE_H264_HIGH_422_INTRA: s = "high422"; break;
        case AV_PROFILE_H264_HIGH_444_PREDICTIVE: case AV_PROFILE_H264_HIGH_444_INTRA: s = "high444"; break;
        }
        break;
    case AV_CODEC_ID_HEVC:
        switch (p->profile) {
        case AV_PROFILE_HEVC_MAIN: s = "main"; break;
        case AV_PROFILE_HEVC_MAIN_10: s = "main10"; break;
        case AV_PROFILE_HEVC_REXT: s = "rext"; break;
        }
        break;
    case AV_CODEC_ID_AV1:
        switch (p->profile) {
        case AV_PROFILE_AV1_MAIN: s = p->bits_per_raw_sample > 8 ? "main10" : "main"; break;
        case AV_PROFILE_AV1_HIGH: s = "high"; break;
        case AV_PROFILE_AV1_PROFESSIONAL: s = "professional"; break;
        }
        break;
    case AV_CODEC_ID_VP9:
        if (p->profile >= 0 && p->profile <= 3) {
            snprintf(out, n, "%d", p->profile);
            return;
        }
        break;
    default: break;
    }
    copy_str(out, n, s);
}

// Media3's names of subtitle formats; NULL for one neither offered nor burnt in (closed captions, teletext...).
static const char *sub_mime(enum AVCodecID id) {
    switch (id) {
    case AV_CODEC_ID_SUBRIP: case AV_CODEC_ID_TEXT: return "application/x-subrip";
    case AV_CODEC_ID_ASS: case AV_CODEC_ID_SSA: return "text/x-ssa";
    case AV_CODEC_ID_MOV_TEXT: return "application/x-quicktime-tx3g";
    case AV_CODEC_ID_WEBVTT: return "text/vtt";
    case AV_CODEC_ID_HDMV_PGS_SUBTITLE: return "application/pgs";
    case AV_CODEC_ID_DVD_SUBTITLE: return "application/vobsub";
    case AV_CODEC_ID_DVB_SUBTITLE: return "application/dvbsubs";
    default: return NULL;
    }
}

static const char *container_mime(const AVFormatContext *ic, int webm) {
    const char *n = ic->iformat->name;
    if (strstr(n, "matroska")) return webm ? "video/webm" : "video/x-matroska";
    if (strstr(n, "mov") || strstr(n, "mp4")) {
        const AVDictionaryEntry *b = av_dict_get(ic->metadata, "major_brand", NULL, 0);
        return b && !strncmp(b->value, "qt", 2) ? "video/quicktime" : "video/mp4";
    }
    if (!strcmp(n, "mpegts")) return "video/mp2t";
    if (!strcmp(n, "avi")) return "video/x-msvideo";
    if (!strcmp(n, "flv")) return "video/x-flv";
    if (!strcmp(n, "mpeg") || !strcmp(n, "mpegvideo")) return "video/mpeg";
    if (!strcmp(n, "asf")) return "video/x-ms-asf";
    if (!strcmp(n, "ogg")) return "video/ogg";
    if (!strcmp(n, "mp3")) return "audio/mpeg";
    if (!strcmp(n, "flac")) return "audio/flac";
    if (!strcmp(n, "wav")) return "audio/wav";
    if (!strcmp(n, "aac")) return "audio/aac";
    return "application/octet-stream";
}

static int bits_of(const AVCodecParameters *p) {
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(p->format);
    if (d) return d->comp[0].depth;
    return p->bits_per_raw_sample > 0 ? p->bits_per_raw_sample : 8;
}

static void hdr_of(const AVStream *st, char *out, size_t n) {
    const AVCodecParameters *p = st->codecpar;
    const AVPacketSideData *dv =
        av_packet_side_data_get(p->coded_side_data, p->nb_coded_side_data, AV_PKT_DATA_DOVI_CONF);
    if (dv && dv->size >= 4) {
        // AVDOVIDecoderConfigurationRecord: dv_version_major, minor, then dv_profile.
        int profile = dv->data[2];
        snprintf(out, n, "dv%d", profile);
        return;
    }
    if (p->color_trc == AVCOL_TRC_SMPTE2084) copy_str(out, n, "hdr10");
    else if (p->color_trc == AVCOL_TRC_ARIB_STD_B67) copy_str(out, n, "hlg");
    else copy_str(out, n, "");
}

// The sender's reader for a file it fetches itself (a link it relays, PROTOCOL.md 4b): a path "luchio:<what>" is
// read through it, so this FFmpeg needs no network of its own and the link keeps the sender's headers and cookies.
static LuchReader reader;
void luch_conv_set_reader(const LuchReader *r) { reader = *r; }

#define IO_PREFIX "luchio:"
#define IO_BUF 65536

typedef struct Io {
    void *h;  // the reader's handle
} Io;

static int io_read(void *opaque, uint8_t *buf, int n) {
    Io *io = opaque;
    int r = reader.read(io->h, buf, n);
    return r == 0 ? AVERROR_EOF : r < 0 ? AVERROR(EIO) : r;
}

static int64_t io_seek(void *opaque, int64_t off, int whence) {
    Io *io = opaque;
    return reader.seek(io->h, off, whence & ~AVSEEK_FORCE);
}

// avformat_close_input, and a reader's handle and buffer with it.
static void close_input(AVFormatContext **ic) {
    if (!*ic) return;
    AVIOContext *pb = ((*ic)->flags & AVFMT_FLAG_CUSTOM_IO) ? (*ic)->pb : NULL;
    avformat_close_input(ic);
    if (pb) {
        Io *io = pb->opaque;
        reader.close(io->h);
        free(io);
        av_freep(&pb->buffer);
        avio_context_free(&pb);
    }
}

static int open_input(AVFormatContext **ic, const char *path, char *err, size_t en) {
    if (!strncmp(path, IO_PREFIX, strlen(IO_PREFIX))) {
        if (!reader.open) { snprintf(err, en, "no reader for %s", path); return AVERROR(ENOSYS); }
        void *h = reader.open(path + strlen(IO_PREFIX));
        if (!h) { snprintf(err, en, "open: the link did not answer"); return AVERROR(EIO); }
        Io *io = calloc(1, sizeof *io);
        uint8_t *buf = av_malloc(IO_BUF);
        AVIOContext *pb = io && buf ? avio_alloc_context(buf, IO_BUF, 0, io, io_read, NULL, io_seek) : NULL;
        *ic = pb ? avformat_alloc_context() : NULL;
        if (!*ic) {
            reader.close(h);
            free(io);
            if (pb) avio_context_free(&pb);
            av_free(buf);
            snprintf(err, en, "out of memory");
            return AVERROR(ENOMEM);
        }
        io->h = h;
        (*ic)->pb = pb;
        (*ic)->flags |= AVFMT_FLAG_CUSTOM_IO;
        int r = avformat_open_input(ic, NULL, NULL, NULL);
        if (r < 0) {
            // avformat_open_input freed the context, not the reader's side.
            reader.close(h);
            free(io);
            av_freep(&pb->buffer);
            avio_context_free(&pb);
            say(err, en, "open", r);
            return r;
        }
    } else {
        int r = avformat_open_input(ic, path, NULL, NULL);
        if (r < 0) { say(err, en, "open", r); return r; }
    }
    int r = avformat_find_stream_info(*ic, NULL);
    if (r < 0) { say(err, en, "stream info", r); close_input(ic); return r; }
    return 0;
}

int luch_conv_probe(const char *path, LuchProbe *out, char *err, size_t en) {
    memset(out, 0, sizeof *out);
    AVFormatContext *ic = NULL;
    int r = open_input(&ic, path, err, en);
    if (r < 0) return r;
    out->dur = ic->duration > 0 ? ic->duration / (double)AV_TIME_BASE : 0;
    out->vindex = -1;
    int webm = 1;
    int v = av_find_best_stream(ic, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (v >= 0 && !(ic->streams[v]->disposition & AV_DISPOSITION_ATTACHED_PIC)) {
        AVStream *st = ic->streams[v];
        AVCodecParameters *p = st->codecpar;
        const char *m = video_mime(p->codec_id);
        if (m) copy_str(out->vcodec, sizeof out->vcodec, m);
        else snprintf(out->vcodec, sizeof out->vcodec, "video/x-ffmpeg-%s", avcodec_get_name(p->codec_id));
        profile_name(p, out->vprofile, sizeof out->vprofile);
        out->bits = bits_of(p);
        out->w = p->width;
        out->h = p->height;
        AVRational fr = st->avg_frame_rate.num ? st->avg_frame_rate : st->r_frame_rate;
        out->fps = fr.den ? av_q2d(fr) : 0;
        hdr_of(st, out->hdr, sizeof out->hdr);
        out->vindex = v;
        webm &= p->codec_id == AV_CODEC_ID_VP8 || p->codec_id == AV_CODEC_ID_VP9 || p->codec_id == AV_CODEC_ID_AV1;
    }
    for (unsigned i = 0; i < ic->nb_streams && out->na < LUCH_MAX_TRACKS; i++) {
        AVCodecParameters *p = ic->streams[i]->codecpar;
        if (p->codec_type != AVMEDIA_TYPE_AUDIO) continue;
        const char *m = sound_mime(p);
        LuchTrack *t = &out->a[out->na++];
        if (m) copy_str(t->codec, sizeof t->codec, m);
        else snprintf(t->codec, sizeof t->codec, "audio/x-ffmpeg-%s", avcodec_get_name(p->codec_id));
        t->ch = p->ch_layout.nb_channels;
        t->index = (int)i;
        const AVDictionaryEntry *lang = av_dict_get(ic->streams[i]->metadata, "language", NULL, 0);
        if (lang && strcmp(lang->value, "und")) copy_str(t->lang, sizeof t->lang, lang->value);
        const AVDictionaryEntry *title = av_dict_get(ic->streams[i]->metadata, "title", NULL, 0);
        if (title) copy_utf8(t->title, sizeof t->title, title->value);
        webm &= p->codec_id == AV_CODEC_ID_OPUS || p->codec_id == AV_CODEC_ID_VORBIS;
    }
    for (unsigned i = 0; i < ic->nb_streams && out->ns < LUCH_MAX_SUBS; i++) {
        AVStream *st = ic->streams[i];
        if (st->codecpar->codec_type != AVMEDIA_TYPE_SUBTITLE) continue;
        // One of neither kind (closed captions, teletext) takes no place: a film's many tracks fit.
        const char *m = sub_mime(st->codecpar->codec_id);
        if (!m) continue;
        LuchSub *t = &out->s[out->ns++];
        copy_str(t->codec, sizeof t->codec, m);
        t->index = (int)i;
        const AVDictionaryEntry *lang = av_dict_get(st->metadata, "language", NULL, 0);
        if (lang && strcmp(lang->value, "und")) copy_str(t->lang, sizeof t->lang, lang->value);
        const AVDictionaryEntry *title = av_dict_get(st->metadata, "title", NULL, 0);
        if (title) copy_utf8(t->title, sizeof t->title, title->value);
        t->def = !!(st->disposition & AV_DISPOSITION_DEFAULT);
        t->forced = !!(st->disposition & AV_DISPOSITION_FORCED);
        // WebM takes WebVTT only.
        webm &= st->codecpar->codec_id == AV_CODEC_ID_WEBVTT;
    }
    copy_str(out->container, sizeof out->container, container_mime(ic, webm));
    close_input(&ic);
    return 0;
}

// The video's keyframe times in seconds, ascending: from the file's index where it has one (MP4, Matroska's cues,
// AVI), else by reading every packet (MPEG-TS). Returns how many (at most max), or a negative error.
int luch_conv_keys(const char *path, double *out, int max, char *err, size_t en) {
    AVFormatContext *ic = NULL;
    int r = open_input(&ic, path, err, en);
    if (r < 0) return r;
    int v = av_find_best_stream(ic, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (v < 0) { close_input(&ic); return 0; }
    AVStream *st = ic->streams[v];
    // Matroska reads its cues on the first seek.
    av_seek_frame(ic, v, 0, AVSEEK_FLAG_BACKWARD);
    int n = 0;
    int entries = avformat_index_get_entries_count(st);
    for (int i = 0; i < entries && n < max; i++) {
        const AVIndexEntry *e = avformat_index_get_entry(st, i);
        if (e && (e->flags & AVINDEX_KEYFRAME) && e->timestamp != AV_NOPTS_VALUE) {
            double t = (e->timestamp - (st->start_time != AV_NOPTS_VALUE ? st->start_time : 0)) * av_q2d(st->time_base);
            if (n == 0 || t > out[n - 1]) out[n++] = t;
        }
    }
    if (n < 2) {
        n = 0;
        av_seek_frame(ic, -1, 0, AVSEEK_FLAG_BACKWARD | AVSEEK_FLAG_BYTE);
        for (unsigned i = 0; i < ic->nb_streams; i++)
            if ((int)i != v) ic->streams[i]->discard = AVDISCARD_ALL;
        AVPacket *pkt = av_packet_alloc();
        while (n < max && av_read_frame(ic, pkt) >= 0) {
            if (pkt->stream_index == v && (pkt->flags & AV_PKT_FLAG_KEY)) {
                int64_t ts = pkt->pts != AV_NOPTS_VALUE ? pkt->pts : pkt->dts;
                if (ts != AV_NOPTS_VALUE) {
                    double t = (ts - (st->start_time != AV_NOPTS_VALUE ? st->start_time : 0)) * av_q2d(st->time_base);
                    if (n == 0 || t > out[n - 1]) out[n++] = t;
                }
            }
            av_packet_unref(pkt);
        }
        av_packet_free(&pkt);
    }
    close_input(&ic);
    return n;
}

// ---------------------------------------------------------------------------------------------------------------
// Text subtitles as WebVTT (HLS subtitle renditions): each cue's text taken out of its packet in code, no FFmpeg
// subtitle decoder needed; every text track in one pass over the file.

// A growing string; `bad` once memory ran out.
typedef struct Str {
    char *p;
    size_t len, cap;
    int bad;
} Str;

static void str_add(Str *s, const char *d, size_t n) {
    if (s->bad) return;
    if (s->len + n + 1 > s->cap) {
        size_t cap = s->cap ? s->cap : 256;
        while (cap < s->len + n + 1) cap *= 2;
        char *p = realloc(s->p, cap);
        if (!p) { s->bad = 1; return; }
        s->p = p;
        s->cap = cap;
    }
    memcpy(s->p + s->len, d, n);
    s->len += n;
    s->p[s->len] = 0;
}

static void str_put(Str *s, const char *z) { str_add(s, z, strlen(z)); }

// Code point `c` as UTF-8.
static void str_cp(Str *s, uint32_t c) {
    char b[4];
    if (c < 0x80) { b[0] = (char)c; str_add(s, b, 1); }
    else if (c < 0x800) { b[0] = (char)(0xC0 | c >> 6); b[1] = (char)(0x80 | (c & 63)); str_add(s, b, 2); }
    else if (c < 0x10000) {
        b[0] = (char)(0xE0 | c >> 12); b[1] = (char)(0x80 | (c >> 6 & 63)); b[2] = (char)(0x80 | (c & 63));
        str_add(s, b, 3);
    } else {
        b[0] = (char)(0xF0 | c >> 18); b[1] = (char)(0x80 | (c >> 12 & 63)); b[2] = (char)(0x80 | (c >> 6 & 63));
        b[3] = (char)(0x80 | (c & 63));
        str_add(s, b, 4);
    }
}

// `d` as valid UTF-8, carriage returns and NULs left out: a byte that starts no whole character becomes U+FFFD (a
// track in a legacy code page shows its marks, not broken text). UTF-16 with its byte order mark (MP4's timed text
// may be) is read as such.
static void utf8_clean(Str *s, const uint8_t *d, size_t n) {
    if (n >= 2 && ((d[0] == 0xFE && d[1] == 0xFF) || (d[0] == 0xFF && d[1] == 0xFE))) {
        int be = d[0] == 0xFE;
        for (size_t i = 2; i + 1 < n; i += 2) {
            uint32_t c = be ? (uint32_t)(d[i] << 8 | d[i + 1]) : (uint32_t)(d[i + 1] << 8 | d[i]);
            if (c >= 0xD800 && c < 0xDC00 && i + 3 < n) {
                uint32_t lo = be ? (uint32_t)(d[i + 2] << 8 | d[i + 3]) : (uint32_t)(d[i + 3] << 8 | d[i + 2]);
                if (lo >= 0xDC00 && lo < 0xE000) { c = 0x10000 + ((c - 0xD800) << 10) + (lo - 0xDC00); i += 2; }
            }
            if (c >= 0xD800 && c < 0xE000) c = 0xFFFD;
            if (c && c != '\r') str_cp(s, c);
        }
        return;
    }
    for (size_t i = 0; i < n;) {
        uint8_t b = d[i];
        if (b < 0x80) {
            if (b && b != '\r') str_add(s, (const char *)&b, 1);
            i++;
            continue;
        }
        size_t need = b >= 0xF0 && b < 0xF5 ? 4 : b >= 0xE0 ? 3 : b >= 0xC2 && b < 0xE0 ? 2 : 0;
        uint32_t c = need == 4 ? b & 7u : need == 3 ? b & 15u : b & 31u;
        size_t k = 1;
        for (; need && k < need && i + k < n && (d[i + k] & 0xC0) == 0x80; k++) c = c << 6 | (d[i + k] & 63u);
        // Overlong, surrogate or past U+10FFFF: not a character.
        int ok = need && k == need && !(need == 3 && (c < 0x800 || (c >= 0xD800 && c < 0xE000))) &&
                 !(need == 4 && (c < 0x10000 || c > 0x10FFFF));
        if (ok) str_add(s, (const char *)d + i, need);
        else str_put(s, "\xEF\xBF\xBD");
        i += ok ? need : (k > 1 ? k : 1);
    }
}

// One character of text into a cue: &, < and > as WebVTT's entities.
static void cue_char(Str *s, char ch) {
    if (ch == '&') str_put(s, "&amp;");
    else if (ch == '<') str_put(s, "&lt;");
    else if (ch == '>') str_put(s, "&gt;");
    else str_add(s, &ch, 1);
}

static int is_letter(char c) { return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z'); }

// SubRip: <i>, <b> and <u> kept (WebVTT has them), <s> and <font ...> dropped, ASS-style {\...} overrides (which
// some SubRip files carry) dropped; anything else is text ("a < b" stays).
static void cue_subrip(Str *s, const char *d, size_t n) {
    for (size_t i = 0; i < n; i++) {
        if (d[i] == '{' && i + 1 < n && d[i + 1] == '\\') {
            size_t j = i + 2;
            while (j < n && d[j] != '}') j++;
            if (j < n) { i = j; continue; }
        }
        if (d[i] == '<') {
            size_t j = i + 1;
            int close = j < n && d[j] == '/';
            j += close;
            size_t name = j;
            while (j < n && is_letter(d[j])) j++;
            size_t len = j - name;
            // Its attributes (a font's colour) up to the closing bracket, on the same line.
            while (j < n && d[j] != '>' && d[j] != '<' && d[j] != '\n') j++;
            int tag = len > 0 && j < n && d[j] == '>';
            char t = len == 1 ? (char)(d[name] | 0x20) : 0;
            int font = len == 4 && (d[name] | 0x20) == 'f' && (d[name + 1] | 0x20) == 'o' &&
                       (d[name + 2] | 0x20) == 'n' && (d[name + 3] | 0x20) == 't';
            if (tag && (t == 'i' || t == 'b' || t == 'u' || t == 's' || font)) {
                if (t == 'i' || t == 'b' || t == 'u') {
                    char out[4] = {'<', '/', t, '>'};
                    if (close) str_add(s, out, 4);
                    else { out[1] = t; out[2] = '>'; str_add(s, out, 3); }
                }
                i = j;
                continue;
            }
        }
        cue_char(s, d[i]);
    }
}

// ASS/SSA as Matroska and FFmpeg carry it, "ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text": the
// first eight fields dropped, the {...} override blocks too (and a drawing's commands, {\p1} to {\p0}); \N a line
// break, \n a space (a soft break), \h a no-break space.
static void cue_ass(Str *s, const char *d, size_t n) {
    size_t i = 0;
    for (int commas = 0; i < n && commas < 8; i++)
        if (d[i] == ',') commas++;
    int drawing = 0;
    for (; i < n; i++) {
        if (d[i] == '{') {
            size_t j = i + 1;
            while (j < n && d[j] != '}') {
                if (d[j] == '\\' && j + 2 < n && d[j + 1] == 'p' && d[j + 2] >= '0' && d[j + 2] <= '9')
                    drawing = d[j + 2] != '0';
                j++;
            }
            i = j;
            continue;
        }
        if (drawing) continue;
        if (d[i] == '\\' && i + 1 < n && (d[i + 1] == 'N' || d[i + 1] == 'n' || d[i + 1] == 'h')) {
            str_put(s, d[i + 1] == 'N' ? "\n" : d[i + 1] == 'n' ? " " : "\xc2\xa0");
            i++;
            continue;
        }
        cue_char(s, d[i]);
    }
}

// WebVTT in MP4 (ISO 14496-30): a cue is a 'vttc' box of 'payl' (its text) and 'sttg' (its settings); 'vtte' is
// none. Into *text and *settings (pointers into `d`); 0 when it is no such box.
static int wvtt_box(const uint8_t *d, size_t n, const uint8_t **text, size_t *tl, const uint8_t **set, size_t *sl) {
    *text = *set = NULL;
    *tl = *sl = 0;
    if (n < 8 || (memcmp(d + 4, "vttc", 4) && memcmp(d + 4, "vtte", 4))) return 0;
    size_t end = (size_t)d[0] << 24 | d[1] << 16 | d[2] << 8 | d[3];
    if (end < 8 || end > n) end = n;
    for (size_t at = 8; at + 8 <= end;) {
        size_t size = (size_t)d[at] << 24 | d[at + 1] << 16 | d[at + 2] << 8 | d[at + 3];
        if (size < 8 || at + size > end) break;
        if (!memcmp(d + at + 4, "payl", 4)) { *text = d + at + 8; *tl = size - 8; }
        if (!memcmp(d + at + 4, "sttg", 4)) { *set = d + at + 8; *sl = size - 8; }
        at += size;
    }
    return 1;
}

typedef struct Cue {
    double start, end;  // seconds from the film's start; end <= start: until the next
    char *text;
    char *settings;     // WebVTT's cue settings, or NULL
    int n;              // the order it was read in
} Cue;

// A file made in memory, which its muxer may seek in (to write Matroska's index and length at its end).
typedef struct Mem {
    uint8_t *buf;
    size_t len, cap, pos;
} Mem;

typedef struct Track {
    int index;
    AVStream *st;
    Cue *cues;
    int n, cap;
    // A picture track (PGS, DVD's, DVB's): its packets written as they are into a Matroska file of it alone.
    // One that fails is left out (no file), the others go on; so is one with nothing in it.
    AVFormatContext *mks;
    Mem mem;
    int64_t shift;  // the film's start in the track's time base: its times from the film's start
    int pic;        // a picture track (mks may be gone: it failed)
    int64_t npk;    // packets written
    int64_t last;   // the last one's dts (a muxer refuses one going back: such a one is left out)
} Track;

static int cue_cmp(const void *a, const void *b) {
    const Cue *x = a, *y = b;
    if (x->start != y->start) return x->start < y->start ? -1 : 1;
    return x->n - y->n;
}

// A cue's text with no blank line in it (one would end the cue) and none around it.
static void cue_tidy(char *t) {
    char *w = t;
    for (char *r = t; *r; r++) {
        if (*r == '\n' && (w == t || w[-1] == '\n')) continue;
        *w++ = *r;
    }
    while (w > t && (w[-1] == '\n' || w[-1] == ' ')) w--;
    *w = 0;
}

static void vtt_time(Str *s, double t) {
    long long ms = llrint(t * 1000);
    if (ms < 0) ms = 0;
    char b[32];
    snprintf(b, sizeof b, "%02lld:%02lld:%02lld.%03lld", ms / 3600000, ms / 60000 % 60, ms / 1000 % 60, ms % 1000);
    str_put(s, b);
}

// A cue out of one packet of track `t` (0: none, its text empty; -1: out of memory).
static int add_cue(Track *t, AVPacket *pkt, double origin) {
    enum AVCodecID id = t->st->codecpar->codec_id;
    const uint8_t *d = pkt->data;
    size_t size = pkt->size;
    const uint8_t *set = NULL;
    size_t sl = 0;
    if (id == AV_CODEC_ID_MOV_TEXT) {
        // A 2-byte length, the text, then style boxes.
        size_t m = size >= 2 ? (size_t)(d[0] << 8 | d[1]) : 0;
        if (m > size - 2) m = size >= 2 ? size - 2 : 0;
        d += 2;
        size = m;
    } else if (id == AV_CODEC_ID_WEBVTT) {
        const uint8_t *text;
        size_t tl;
        if (wvtt_box(d, size, &text, &tl, &set, &sl)) { d = text; size = tl; }
        else set = av_packet_get_side_data(pkt, AV_PKT_DATA_WEBVTT_SETTINGS, &sl);
    }
    if (!d || !size) return 0;
    Str in = {0}, t_ = {0};
    utf8_clean(&in, d, size);
    if (in.p) {
        if (id == AV_CODEC_ID_ASS || id == AV_CODEC_ID_SSA) cue_ass(&t_, in.p, in.len);
        else if (id == AV_CODEC_ID_WEBVTT) str_add(&t_, in.p, in.len);  // WebVTT's own markup already
        else if (id == AV_CODEC_ID_MOV_TEXT) for (size_t i = 0; i < in.len; i++) cue_char(&t_, in.p[i]);
        else cue_subrip(&t_, in.p, in.len);
    }
    int bad = in.bad || t_.bad;
    free(in.p);
    if (bad) { free(t_.p); return -1; }
    if (t_.p) cue_tidy(t_.p);
    if (!t_.p || !t_.p[0]) { free(t_.p); return 0; }
    if (t->n == t->cap) {
        int cap = t->cap ? t->cap * 2 : 64;
        Cue *c = realloc(t->cues, cap * sizeof *c);
        if (!c) { free(t_.p); return -1; }
        t->cues = c;
        t->cap = cap;
    }
    Cue *c = &t->cues[t->n];
    int64_t ts = pkt->pts != AV_NOPTS_VALUE ? pkt->pts : pkt->dts;
    c->n = t->n;
    c->text = t_.p;
    c->settings = NULL;
    c->start = ts * av_q2d(t->st->time_base) - origin;
    c->end = pkt->duration > 0 ? c->start + pkt->duration * av_q2d(t->st->time_base) : -1;
    if (set && sl > 0) {
        Str ss = {0};
        utf8_clean(&ss, set, sl);
        // One line of settings: anything past a line break is not one.
        if (ss.p) ss.p[strcspn(ss.p, "\n")] = 0;
        if (ss.bad) { free(ss.p); free(t_.p); return -1; }
        c->settings = ss.p;
    }
    t->n++;
    return 1;
}

// Track `t`'s cues as one WebVTT file.
static char *track_vtt(Track *t, size_t *len) {
    if (t->n > 1) qsort(t->cues, t->n, sizeof *t->cues, cue_cmp);
    Str s = {0};
    char head[96];
    // The pieces' times are the film's moved on by LUCH_CONV_SHIFT (luch_conv_piece), in 90 kHz for MPEGTS.
    snprintf(head, sizeof head, "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:%lld,LOCAL:00:00:00.000\n\n",
             (long long)llrint(LUCH_CONV_SHIFT * 90000));
    str_put(&s, head);
    for (int i = 0; i < t->n; i++) {
        Cue *c = &t->cues[i];
        // No length given: until the next cue, at most 5 s on.
        double end = c->end;
        if (end <= c->start) {
            end = c->start + 5;
            for (int j = i + 1; j < t->n; j++)
                if (t->cues[j].start > c->start) {
                    if (t->cues[j].start < end) end = t->cues[j].start;
                    break;
                }
        }
        if (end <= 0) continue;
        vtt_time(&s, c->start > 0 ? c->start : 0);
        str_put(&s, " --> ");
        vtt_time(&s, end);
        if (c->settings && c->settings[0]) { str_put(&s, " "); str_put(&s, c->settings); }
        str_put(&s, "\n");
        str_put(&s, c->text);
        str_put(&s, "\n\n");
    }
    if (s.bad) { free(s.p); return NULL; }
    *len = s.len;
    return s.p;
}

void luch_conv_free(void *p) { free(p); }

// avio's write callback took a non-const buffer before FFmpeg 7.
#if LIBAVFORMAT_VERSION_MAJOR >= 61
static int mem_write(void *opaque, const uint8_t *data, int size) {
#else
static int mem_write(void *opaque, uint8_t *data, int size) {
#endif
    Mem *m = opaque;
    if (m->pos + size > m->cap) {
        size_t cap = m->cap ? m->cap : 1 << 16;
        while (cap < m->pos + size) cap *= 2;
        uint8_t *b = realloc(m->buf, cap);
        if (!b) return AVERROR(ENOMEM);
        m->buf = b;
        m->cap = cap;
    }
    memcpy(m->buf + m->pos, data, size);
    m->pos += size;
    if (m->pos > m->len) m->len = m->pos;
    return size;
}

static int64_t mem_seek(void *opaque, int64_t off, int whence) {
    Mem *m = opaque;
    if (whence == AVSEEK_SIZE) return m->len;
    int64_t at = whence == SEEK_CUR ? (int64_t)m->pos + off : whence == SEEK_END ? (int64_t)m->len + off : off;
    if (at < 0 || (size_t)at > m->len) return AVERROR(EINVAL);
    m->pos = at;
    return at;
}

static int is_picture_sub(enum AVCodecID id) {
    return id == AV_CODEC_ID_HDMV_PGS_SUBTITLE || id == AV_CODEC_ID_DVD_SUBTITLE || id == AV_CODEC_ID_DVB_SUBTITLE;
}

// The Matroska file of picture track `t`: its one stream as the film's (codec, language, title, the default and
// forced marks), its header written.
static int mks_open(Track *t, int64_t film_start, char *err, size_t en) {
    int r = avformat_alloc_output_context2(&t->mks, NULL, "matroska", NULL);
    if (r < 0) { say(err, en, "matroska", r); return r; }
    AVStream *os = avformat_new_stream(t->mks, NULL);
    uint8_t *iob = av_malloc(65536);
    if (!os || !iob) { av_free(iob); snprintf(err, en, "out of memory"); return AVERROR(ENOMEM); }
    t->mks->pb = avio_alloc_context(iob, 65536, 1, &t->mem, NULL, mem_write, mem_seek);
    if (!t->mks->pb) { av_free(iob); snprintf(err, en, "out of memory"); return AVERROR(ENOMEM); }
    if ((r = avcodec_parameters_copy(os->codecpar, t->st->codecpar)) < 0) { say(err, en, "matroska", r); return r; }
    os->codecpar->codec_tag = 0;
    os->time_base = t->st->time_base;
    os->disposition = t->st->disposition & (AV_DISPOSITION_DEFAULT | AV_DISPOSITION_FORCED);
    av_dict_copy(&os->metadata, t->st->metadata, 0);
    t->shift = film_start != AV_NOPTS_VALUE ? av_rescale_q(film_start, AV_TIME_BASE_Q, t->st->time_base) : 0;
    // The same bytes each time it is made (no random ids): a player that fetches it again gets the same file.
    t->mks->flags |= AVFMT_FLAG_BITEXACT;
    AVDictionary *o = NULL;
    // The marks as the film's, not the muxer's guess of a default track.
    av_dict_set(&o, "default_mode", "passthrough", 0);
    r = avformat_write_header(t->mks, &o);
    av_dict_free(&o);
    if (r < 0) say(err, en, "matroska", r);
    return r < 0 ? r : 0;
}

// One packet of picture track `t` into its file, its times from the film's start (one before it is left out).
static int mks_packet(Track *t, AVPacket *pkt) {
    if (pkt->pts != AV_NOPTS_VALUE) pkt->pts -= t->shift;
    if (pkt->dts != AV_NOPTS_VALUE) pkt->dts -= t->shift;
    int64_t ts = pkt->pts != AV_NOPTS_VALUE ? pkt->pts : pkt->dts;
    if (ts < 0) return 0;
    // A packet whose time goes back (a wrap, a jump in the film) is left out: the muxer would refuse it.
    int64_t dts = pkt->dts != AV_NOPTS_VALUE ? pkt->dts : ts;
    if (t->npk && dts < t->last) return 0;
    t->last = dts;
    pkt->stream_index = 0;
    pkt->pos = -1;
    av_packet_rescale_ts(pkt, t->st->time_base, t->mks->streams[0]->time_base);
    int r = av_write_frame(t->mks, pkt);
    if (r >= 0) t->npk++;
    return r;
}

// Picture track `t`'s file ended (its index and length written), handed over in memory free() lets go of.
static char *mks_close(Track *t, size_t *len) {
    int r = av_write_trailer(t->mks);
    avio_flush(t->mks->pb);
    if (r < 0 || t->mks->pb->error < 0) return NULL;
    char *out = (char *)t->mem.buf;
    *len = t->mem.len;
    t->mem.buf = NULL;
    return out ? out : calloc(1, 1);
}

static void mks_free(Track *t) {
    if (t->mks) {
        if (t->mks->pb) { av_freep(&t->mks->pb->buffer); avio_context_free(&t->mks->pb); }
        avformat_free_context(t->mks);
        t->mks = NULL;
    }
    free(t->mem.buf);
    t->mem.buf = NULL;
}

size_t luch_conv_struct_size(int which) { return which ? sizeof(LuchConvCfg) : sizeof(LuchProbe); }

int luch_conv_vtt(const char *path, const int *index, int n, const volatile int *stop, char **out, size_t *len,
                  char *err, size_t en) {
    for (int k = 0; k < n; k++) { out[k] = NULL; len[k] = 0; }
    if (n <= 0 || n > LUCH_MAX_SUBS) { snprintf(err, en, "%d subtitle tracks asked for", n); return AVERROR(EINVAL); }
    AVFormatContext *ic = NULL;
    int r = open_input(&ic, path, err, en);
    if (r < 0) return r;
    Track *tracks = calloc(n, sizeof *tracks);
    AVPacket *pkt = av_packet_alloc();
    if (!tracks || !pkt) { snprintf(err, en, "out of memory"); r = AVERROR(ENOMEM); goto done; }
    for (int k = 0; k < n; k++) {
        int i = index[k];
        enum AVCodecID id = i >= 0 && i < (int)ic->nb_streams ? ic->streams[i]->codecpar->codec_id : AV_CODEC_ID_NONE;
        if (id != AV_CODEC_ID_SUBRIP && id != AV_CODEC_ID_TEXT && id != AV_CODEC_ID_ASS && id != AV_CODEC_ID_SSA &&
            id != AV_CODEC_ID_MOV_TEXT && id != AV_CODEC_ID_WEBVTT && !is_picture_sub(id)) {
            snprintf(err, en, "stream %d is no subtitle track of text or pictures (%s)", i, avcodec_get_name(id));
            r = AVERROR(EINVAL);
            goto done;
        }
        tracks[k].index = i;
        tracks[k].st = ic->streams[i];
        tracks[k].pic = is_picture_sub(id);
        // A picture track that cannot be made is left out, the others go on.
        if (tracks[k].pic && mks_open(&tracks[k], ic->start_time, err, en) < 0) {
            fprintf(stderr, "[conv] picture subtitles of stream %d left out: %s\n", i, err);
            mks_free(&tracks[k]);
        }
    }
    r = 0;
    for (unsigned i = 0; i < ic->nb_streams; i++) {
        int asked = 0;
        for (int k = 0; k < n; k++) asked |= tracks[k].index == (int)i;
        if (!asked) ic->streams[i]->discard = AVDISCARD_ALL;
    }
    // The same origin as the pieces' (luch_conv_open): the input's start.
    double origin = ic->start_time != AV_NOPTS_VALUE ? ic->start_time / (double)AV_TIME_BASE : 0;
    while ((r = av_read_frame(ic, pkt)) >= 0) {
        if (stop && *stop) { av_packet_unref(pkt); r = AVERROR_EXIT; break; }
        int64_t ts = pkt->pts != AV_NOPTS_VALUE ? pkt->pts : pkt->dts;
        for (int k = 0; k < n && ts != AV_NOPTS_VALUE && pkt->data; k++) {
            if (pkt->stream_index != tracks[k].index) continue;
            if (tracks[k].pic) {
                int w = tracks[k].mks ? mks_packet(&tracks[k], pkt) : 0;
                if (w < 0) {
                    char e[128];
                    av_strerror(w, e, sizeof e);
                    fprintf(stderr, "[conv] picture subtitles of stream %d left out: %s\n", tracks[k].index, e);
                    mks_free(&tracks[k]);
                }
                break;
            }
            if (add_cue(&tracks[k], pkt, origin) < 0) r = AVERROR(ENOMEM);
        }
        av_packet_unref(pkt);
        if (r < 0) break;
    }
    // The end of the file is the only good end: a read that failed midway would give a track cut short.
    if (r == AVERROR_EOF) r = 0;
    else if (r == AVERROR_EXIT) snprintf(err, en, "stopped");
    else if (r == AVERROR(ENOMEM)) snprintf(err, en, "out of memory");
    else if (r < 0) say(err, en, "read", r);
    for (int k = 0; k < n && r >= 0; k++) {
        // A picture track left out, or with nothing in it: no file (out NULL, len 0).
        if (tracks[k].pic) {
            if (tracks[k].mks && tracks[k].npk) out[k] = mks_close(&tracks[k], &len[k]);
            continue;
        }
        out[k] = track_vtt(&tracks[k], &len[k]);
        if (!out[k]) { snprintf(err, en, "out of memory"); r = AVERROR(ENOMEM); }
    }
    if (r < 0)
        for (int k = 0; k < n; k++) { free(out[k]); out[k] = NULL; len[k] = 0; }
done:
    for (int k = 0; tracks && k < n; k++) {
        for (int i = 0; i < tracks[k].n; i++) { free(tracks[k].cues[i].text); free(tracks[k].cues[i].settings); }
        free(tracks[k].cues);
        mks_free(&tracks[k]);
    }
    free(tracks);
    av_packet_free(&pkt);
    close_input(&ic);
    return r;
}

// ---------------------------------------------------------------------------------------------------------------
// The converter.

typedef struct Out {
    AVPacket *pkt;
    double t;  // presentation time, seconds from the file's start
    struct Out *next;
} Out;

typedef struct Lane {
    int in;            // input stream index, -1 none
    int out;           // output stream index
    AVStream *ist;
    AVCodecContext *dec, *enc;
    Out *head, *tail;  // output packets in order, not written yet
    int done;          // no more output
    // video
    struct SwsContext *sws;
    struct SwsContext *sws_out;  // HDR to SDR: tone-mapped RGB into the encoder's format
    AVFrame *rgb;                // HDR to SDR: the picture in RGB at the encoder's size, tone-mapped in place
    AVBufferRef *hw_frames;
    int64_t next_force;  // the next segment's start in the encoder's time base
    int frame_n;
    int gpu_said;      // "decoded on the GPU" said
    int gpu_failed;    // a picture decoded on the GPU could not be read back: decode on the processor from now on
    // sound
    SwrContext *swr;
    AVAudioFifo *fifo;
    int64_t next_pts;  // in 1/sample_rate
    int started;
    double in_t;       // the latest input time read for this lane in the run, seconds
} Lane;

struct LuchConv {
    LuchConvCfg cfg;
    AVFormatContext *ic, *oc;
    Lane v, a;
    AVPacket *pkt;
    AVFrame *frame, *sframe;
    double start;      // where the current run began, seconds
    double origin;     // the input's start time, seconds (MPEG-TS starts at any clock)
    int eof;
    uint8_t *buf;      // what the muxer wrote since it was last taken
    size_t len, cap;
    AVBufferRef *hw_dev;
    uint8_t *init;
    size_t init_len;
    double tol;        // how far before a boundary a copied keyframe still starts the next piece
    int seek_st;       // the stream sought by: the picture's, even when it is not made (-1: the default)
    int failed;        // a write of this piece failed
    double last_end;   // where the run's previous piece ended, seconds (-inf before its first)
    struct Tonemap *tm;  // HDR to SDR's tables, made on the first such picture
    // A picture subtitle track burnt in (cfg.burn): its stream, decoder and what it shows (a list by start).
    int s_in;
    AVStream *s_ist;
    AVCodecContext *s_dec;
    struct Shown *shown;
};

static void shown_free(struct Shown **s);

// How far before a boundary a packet (other than a copied keyframe) already belongs to the next piece: the same
// both where a run starts and where a piece ends, so a packet near a boundary is in exactly one piece.
#define EDGE 0.001
// How far before a run's start the input is sought: a container that seeks by decoding time (MPEG-TS) lands a
// packet or two past where asked, after the keyframe the run starts at.
#define SEEK_BACK 2.0
// How far past a boundary the other lane's output may run while one, whose input has not reached the boundary, has
// nothing for the next piece (its stream ended, or a gap): then that one holds nothing more back.
#define LANE_AHEAD 3.0

// avio's write callback took a non-const buffer before FFmpeg 7.
#if LIBAVFORMAT_VERSION_MAJOR >= 61
static int write_buf(void *opaque, const uint8_t *data, int size) {
#else
static int write_buf(void *opaque, uint8_t *data, int size) {
#endif
    LuchConv *c = opaque;
    if (c->len + size > c->cap) {
        size_t cap = c->cap ? c->cap : 1 << 20;
        while (cap < c->len + size) cap *= 2;
        uint8_t *b = realloc(c->buf, cap);
        if (!b) return AVERROR(ENOMEM);
        c->buf = b;
        c->cap = cap;
    }
    memcpy(c->buf + c->len, data, size);
    c->len += size;
    return size;
}

static void push(Lane *l, AVPacket *pkt, AVRational tb, double origin) {
    Out *o = calloc(1, sizeof *o);
    if (!o) return;
    o->pkt = av_packet_clone(pkt);
    if (!o->pkt) { free(o); return; }
    int64_t ts = pkt->pts != AV_NOPTS_VALUE ? pkt->pts : pkt->dts;
    o->t = ts == AV_NOPTS_VALUE ? 0 : ts * av_q2d(tb) - origin;
    if (l->tail) l->tail->next = o; else l->head = o;
    l->tail = o;
}

static void drop_all(Lane *l) {
    while (l->head) {
        Out *o = l->head;
        l->head = o->next;
        av_packet_free(&o->pkt);
        free(o);
    }
    l->tail = NULL;
}

// Threads each decoder and software encoder takes; 0: as many as suit the machine.
static int threads = 0;
void luch_conv_threads(int n) { threads = n; }

static int is_hw(const char *enc) { return strstr(enc, "_vaapi") != NULL; }


// The decoder's pick of the formats it offers: VA-API's surfaces when offered (the hardware decodes this stream),
// else its first software one. A hardware decoder that then will not start is left out by FFmpeg and asked again.
static enum AVPixelFormat pick_vaapi(AVCodecContext *x, const enum AVPixelFormat *fmts) {
    for (const enum AVPixelFormat *f = fmts; *f != AV_PIX_FMT_NONE; f++)
        if (*f == AV_PIX_FMT_VAAPI) return *f;
    for (const enum AVPixelFormat *f = fmts; *f != AV_PIX_FMT_NONE; f++) {
        const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(*f);
        if (d && !(d->flags & AV_PIX_FMT_FLAG_HWACCEL)) return *f;
    }
    (void)x;
    return AV_PIX_FMT_NONE;
}

// The options an encoder `venc` is opened with for `bits` (8 or 10); the software format its pictures come in.
static enum AVPixelFormat encoder_opts(AVCodecContext *e, const char *venc, int bits) {
    enum AVPixelFormat sw = bits > 8 ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;
    if (!strcmp(venc, "libx264")) {
        sw = AV_PIX_FMT_YUV420P;
        av_opt_set(e->priv_data, "preset", "veryfast", 0);
        av_opt_set(e->priv_data, "forced-idr", "1", 0);
    } else if (!strcmp(venc, "libopenh264")) {
        sw = AV_PIX_FMT_YUV420P;
    } else if (strstr(venc, "_nvenc")) {
        av_opt_set(e->priv_data, "preset", "p4", 0);
        av_opt_set(e->priv_data, "forced-idr", "1", 0);
    } else if (strstr(venc, "_videotoolbox")) {
        av_opt_set(e->priv_data, "realtime", "0", 0);
        av_opt_set(e->priv_data, "allow_sw", "0", 0);
        if (bits > 8 && strstr(venc, "hevc")) av_opt_set(e->priv_data, "profile", "main10", 0);
    } else if (strstr(venc, "_mf")) {
        av_opt_set(e->priv_data, "hw_encoding", "1", 0);
        av_opt_set(e->priv_data, "rate_control", "cbr", 0);
    }
    return sw;
}

// VA-API surfaces of `sw`'s layout on `dev` for the encoder `e` (its size set), into `out`.
static int vaapi_frames(AVBufferRef *dev, AVCodecContext *e, enum AVPixelFormat sw, AVBufferRef **out) {
    *out = av_hwframe_ctx_alloc(dev);
    if (!*out) return AVERROR(ENOMEM);
    AVHWFramesContext *f = (AVHWFramesContext *)(*out)->data;
    f->format = AV_PIX_FMT_VAAPI;
    f->sw_format = sw;
    f->width = e->width;
    f->height = e->height;
    f->initial_pool_size = 8;
    int r = av_hwframe_ctx_init(*out);
    if (r < 0) return r;
    e->pix_fmt = AV_PIX_FMT_VAAPI;
    e->hw_frames_ctx = av_buffer_ref(*out);
    av_opt_set_int(e->priv_data, "async_depth", 4, 0);
    return 0;
}

static int open_video_encoder(LuchConv *c, char *err, size_t en) {
    LuchConvCfg *g = &c->cfg;
    const AVCodec *codec = avcodec_find_encoder_by_name(g->venc);
    if (!codec) { snprintf(err, en, "no encoder %s", g->venc); return AVERROR_ENCODER_NOT_FOUND; }
    AVCodecContext *e = avcodec_alloc_context3(codec);
    c->v.enc = e;
    e->width = g->w;
    e->height = g->h;
    AVRational fr = av_d2q(g->fps > 0 ? g->fps : 30, 1001000);
    e->framerate = fr;
    e->time_base = c->v.ist->time_base;
    e->gop_size = (int)lrint((g->fps > 0 ? g->fps : 30) * g->seg);
    e->max_b_frames = 0;
    e->bit_rate = (int64_t)g->kbps * 1000;
    e->rc_max_rate = e->bit_rate * 2;
    e->rc_buffer_size = (int)(e->bit_rate * 2);
    e->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
    e->sample_aspect_ratio = (AVRational){1, 1};
    e->thread_count = threads;
    // 8 bits out is SDR BT.709; 10 keeps the source's colour (HDR on a screen that shows it).
    if (g->bits > 8) {
        AVCodecParameters *p = c->v.ist->codecpar;
        e->color_primaries = p->color_primaries;
        e->color_trc = p->color_trc;
        e->colorspace = p->color_space;
    } else {
        e->color_primaries = AVCOL_PRI_BT709;
        e->color_trc = AVCOL_TRC_BT709;
        e->colorspace = AVCOL_SPC_BT709;
    }
    e->color_range = AVCOL_RANGE_MPEG;
    enum AVPixelFormat sw = encoder_opts(e, g->venc, g->bits);
    if (is_hw(g->venc)) {
        // The device is opened once: every run (each seek) makes only a new encoder on it.
        int r = 0;
        if (!c->hw_dev)
            r = av_hwdevice_ctx_create(&c->hw_dev, AV_HWDEVICE_TYPE_VAAPI, g->device[0] ? g->device : NULL, NULL, 0);
        if (r < 0) { say(err, en, "VA-API device", r); return r; }
        r = vaapi_frames(c->hw_dev, e, sw, &c->v.hw_frames);
        if (r < 0) { say(err, en, "VA-API frames", r); return r; }
    } else {
        e->pix_fmt = sw;
    }
    int r = avcodec_open2(e, codec, NULL);
    if (r < 0) { say(err, en, g->venc, r); return r; }
    c->sframe = av_frame_alloc();
    c->sframe->format = sw;
    c->sframe->width = g->w;
    c->sframe->height = g->h;
    r = av_frame_get_buffer(c->sframe, 0);
    if (r < 0) { say(err, en, "frame", r); return r; }
    return 0;
}

// `hw`: a VA-API device to decode on where the GPU decodes the stream (else in software, as without it).
static int open_decoder(AVStream *st, AVBufferRef *hw, AVCodecContext **out, char *err, size_t en) {
    const AVCodec *d = avcodec_find_decoder(st->codecpar->codec_id);
    if (!d) { snprintf(err, en, "no decoder for %s", avcodec_get_name(st->codecpar->codec_id)); return AVERROR_DECODER_NOT_FOUND; }
    AVCodecContext *x = avcodec_alloc_context3(d);
    avcodec_parameters_to_context(x, st->codecpar);
    x->pkt_timebase = st->time_base;
    x->thread_count = threads;
    if (hw) {
        x->hw_device_ctx = av_buffer_ref(hw);
        x->get_format = pick_vaapi;
        // Room for the frames still being read back besides the decoder's own references.
        x->extra_hw_frames = 4;
    }
    int r = avcodec_open2(x, d, NULL);
    if (r < 0) { avcodec_free_context(&x); say(err, en, "decoder", r); return r; }
    *out = x;
    return 0;
}

static int open_sound_encoder(LuchConv *c, char *err, size_t en) {
    LuchConvCfg *g = &c->cfg;
    const AVCodec *codec = avcodec_find_encoder_by_name(g->aenc);
    if (!codec) { snprintf(err, en, "no encoder %s", g->aenc); return AVERROR_ENCODER_NOT_FOUND; }
    AVCodecContext *e = avcodec_alloc_context3(codec);
    c->a.enc = e;
    int rate = c->a.dec->sample_rate;
    // AC-3 and AAC both take 48 and 44.1 kHz; anything else goes to 48.
    if (rate != 48000 && rate != 44100) rate = 48000;
    e->sample_rate = rate;
    e->sample_fmt = AV_SAMPLE_FMT_FLTP;
    av_channel_layout_default(&e->ch_layout, g->ch > 0 ? g->ch : 2);
    e->bit_rate = (int64_t)g->akbps * 1000;
    e->time_base = (AVRational){1, rate};
    e->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
    int r = avcodec_open2(e, codec, NULL);
    if (r < 0) { say(err, en, g->aenc, r); return r; }
    r = swr_alloc_set_opts2(&c->a.swr, &e->ch_layout, e->sample_fmt, e->sample_rate, &c->a.dec->ch_layout,
                            c->a.dec->sample_fmt, c->a.dec->sample_rate, 0, NULL);
    if (r < 0 || (r = swr_init(c->a.swr)) < 0) { say(err, en, "resampler", r); return r; }
    c->a.fifo = av_audio_fifo_alloc(e->sample_fmt, e->ch_layout.nb_channels, e->frame_size > 0 ? e->frame_size * 4 : 4096);
    return 0;
}

// A new muxer: what it writes is the init piece (ftyp, moov) and then one moof+mdat per flush.
static int open_muxer(LuchConv *c, char *err, size_t en) {
    if (c->oc) {
        // No trailer: what this run wrote went out with its pieces, and an unused muxer has nothing to end.
        av_freep(&c->oc->pb->buffer);
        avio_context_free(&c->oc->pb);
        avformat_free_context(c->oc);
        c->oc = NULL;
    }
    int r = avformat_alloc_output_context2(&c->oc, NULL, "mp4", NULL);
    if (r < 0) { say(err, en, "mp4 muxer", r); return r; }
    unsigned char *iob = av_malloc(65536);
    c->oc->pb = avio_alloc_context(iob, 65536, 1, c, NULL, write_buf, NULL);
    Lane *lanes[2] = {&c->v, &c->a};
    int n = 0;
    for (int i = 0; i < 2; i++) {
        Lane *l = lanes[i];
        if (l->in < 0) continue;
        AVStream *os = avformat_new_stream(c->oc, NULL);
        if (l->enc) {
            avcodec_parameters_from_context(os->codecpar, l->enc);
            os->time_base = l->enc->time_base;
        } else {
            avcodec_parameters_copy(os->codecpar, l->ist->codecpar);
            os->codecpar->codec_tag = 0;
            os->time_base = l->ist->time_base;
        }
        /* HEVC as hvc1 (parameter sets in the sample entry): Apple's players take no hev1, the others take both. */
        if (os->codecpar->codec_id == AV_CODEC_ID_HEVC) os->codecpar->codec_tag = MKTAG('h', 'v', 'c', '1');
        if (l == &c->v) {
            os->avg_frame_rate = l->ist->avg_frame_rate;
            if (l->enc) os->avg_frame_rate = l->enc->framerate;
        }
        l->out = n++;
    }
    AVDictionary *o = NULL;
    av_dict_set(&o, "movflags", "frag_custom+empty_moov+delay_moov+default_base_moof+frag_discont+omit_tfhd_offset", 0);
    av_dict_set(&o, "video_track_timescale", "90000", 0);
    c->oc->avoid_negative_ts = AVFMT_AVOID_NEG_TS_DISABLED;
    c->len = 0;
    r = avformat_write_header(c->oc, &o);
    av_dict_free(&o);
    if (r < 0) { say(err, en, "mp4 header", r); return r; }
    c->len = 0;
    return 0;
}

static uint32_t be32(const uint8_t *p) { return (uint32_t)p[0] << 24 | p[1] << 16 | p[2] << 8 | p[3]; }

// A run's first piece comes after its ftyp and moov (delay_moov: written once the first packets told the muxer
// what it needs, AC-3's frame size among them): the first run's are the init piece, a later run's are the same and
// dropped. Returns where the piece's moof starts.
static size_t split_init(LuchConv *c) {
    size_t at = 0;
    while (at + 8 <= c->len) {
        uint32_t size = be32(c->buf + at);
        if (!memcmp(c->buf + at + 4, "moof", 4) || size < 8 || at + size > c->len) break;
        at += size;
    }
    // The init piece only when a fragment follows it: a muxer that could not write one has written no init.
    if (at && !c->init && at + 8 <= c->len && !memcmp(c->buf + at + 4, "moof", 4)) {
        c->init = malloc(at);
        memcpy(c->init, c->buf, at);
        c->init_len = at;
    }
    return at;
}

// The time of the first (or, `last`, the latest) packet of lane `l` from where the input stands, reading at most `n`
// packets; NAN when none.
static double lane_time(LuchConv *c, Lane *l, int n, int last) {
    double t = NAN;
    while (n-- > 0 && av_read_frame(c->ic, c->pkt) >= 0) {
        if (c->pkt->stream_index == l->in) {
            int64_t ts = c->pkt->pts != AV_NOPTS_VALUE ? c->pkt->pts : c->pkt->dts;
            if (ts != AV_NOPTS_VALUE) {
                double x = ts * av_q2d(l->ist->time_base) - c->origin;
                if (!last) { av_packet_unref(c->pkt); return x; }
                if (isnan(t) || x > t) t = x;
            }
        }
        av_packet_unref(c->pkt);
    }
    return t;
}

// The sound runs from the picture's start to near the file's end (within two pieces): read from the file, as
// containers say little of each stream's own start and length (Matroska: nothing). Leaves the input at its start.
static int sound_covers(LuchConv *c) {
    int ok = 1;
    av_seek_frame(c->ic, -1, 0, AVSEEK_FLAG_BACKWARD);
    // The sound alone (a rendition) is held to the film's start, its picture not read.
    double v0 = c->v.in >= 0 ? lane_time(c, &c->v, 1000, 0) : 0;
    av_seek_frame(c->ic, -1, 0, AVSEEK_FLAG_BACKWARD);
    double a0 = lane_time(c, &c->a, 4000, 0);
    if (isnan(a0) || (!isnan(v0) && a0 - v0 > 0.5)) ok = 0;
    double total = c->ic->duration > 0 ? c->ic->duration / (double)AV_TIME_BASE : 0;
    if (ok && total > 4 * c->cfg.seg) {
        int64_t ts = (int64_t)((total - 2 * c->cfg.seg + c->origin) * AV_TIME_BASE);
        if (avformat_seek_file(c->ic, -1, INT64_MIN, ts, ts, 0) >= 0) {
            double a1 = lane_time(c, &c->a, 1 << 20, 1);
            if (isnan(a1) || a1 < total - 2 * c->cfg.seg) ok = 0;
        }
    }
    av_seek_frame(c->ic, -1, 0, AVSEEK_FLAG_BACKWARD);
    return ok;
}

LuchConv *luch_conv_open(const char *path, const LuchConvCfg *cfg, char *err, size_t en) {
    // The encoders' statistics at every run's end are no news; warnings and errors still are.
    if (av_log_get_level() > AV_LOG_WARNING) av_log_set_level(AV_LOG_WARNING);
    LuchConv *c = calloc(1, sizeof *c);
    c->cfg = *cfg;
    if (c->cfg.seg <= 0) c->cfg.seg = 4;
    c->v.in = c->a.in = c->s_in = -1;
    c->v.in_t = c->a.in_t = c->last_end = -1e9;
    c->pkt = av_packet_alloc();
    c->frame = av_frame_alloc();
    if (open_input(&c->ic, path, err, en) < 0) goto fail;
    c->origin = c->ic->start_time != AV_NOPTS_VALUE ? c->ic->start_time / (double)AV_TIME_BASE : 0;
    c->tol = cfg->tol > 0 ? cfg->tol : 0.25;
    int v = av_find_best_stream(c->ic, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    // The sound alone still seeks by the picture's index (a Matroska file's cues list only the picture: sought by
    // its sound, it would be read through from the last cue).
    c->seek_st = v >= 0 && !(c->ic->streams[v]->disposition & AV_DISPOSITION_ATTACHED_PIC) ? v : -1;
    if (cfg->novideo) v = -1;
    if (v >= 0 && !(c->ic->streams[v]->disposition & AV_DISPOSITION_ATTACHED_PIC)) {
        c->v.in = v;
        c->v.ist = c->ic->streams[v];
    }
    if (cfg->audio >= 0 && cfg->audio < (int)c->ic->nb_streams &&
        c->ic->streams[cfg->audio]->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
        c->a.in = cfg->audio;
        c->a.ist = c->ic->streams[cfg->audio];
    }
    // The picture subtitle track to burn in, where the picture is re-encoded (a track that is none such is not).
    if (c->v.in >= 0 && cfg->venc[0] && cfg->burn >= 0 && cfg->burn < (int)c->ic->nb_streams &&
        c->ic->streams[cfg->burn]->codecpar->codec_type == AVMEDIA_TYPE_SUBTITLE) {
        c->s_ist = c->ic->streams[cfg->burn];
        const AVCodec *d = avcodec_find_decoder(c->s_ist->codecpar->codec_id);
        c->s_dec = d ? avcodec_alloc_context3(d) : NULL;
        if (c->s_dec) {
            avcodec_parameters_to_context(c->s_dec, c->s_ist->codecpar);
            c->s_dec->pkt_timebase = c->s_ist->time_base;
            if (avcodec_open2(c->s_dec, d, NULL) < 0) avcodec_free_context(&c->s_dec);
        }
        // Without its decoder the film still goes, without those subtitles.
        if (c->s_dec) c->s_in = cfg->burn;
        else fprintf(stderr, "[conv] no decoder for %s: its subtitles are not burnt in\n",
                     avcodec_get_name(c->s_ist->codecpar->codec_id));
    }
    for (unsigned i = 0; i < c->ic->nb_streams; i++)
        if ((int)i != c->v.in && (int)i != c->a.in && (int)i != c->s_in) c->ic->streams[i]->discard = AVDISCARD_ALL;
    // AAC in ADTS frames (MPEG-TS, a bare .aac) has no AudioSpecificConfig for the MP4 to carry: converted to AAC
    // rather than copied, the same way in every run.
    if (c->a.in >= 0 && !c->cfg.aenc[0] && c->a.ist->codecpar->codec_id == AV_CODEC_ID_AAC &&
        c->a.ist->codecpar->extradata_size == 0) {
        int ch = c->a.ist->codecpar->ch_layout.nb_channels;
        snprintf(c->cfg.aenc, sizeof c->cfg.aenc, "aac");
        c->cfg.ch = ch > 2 ? 6 : 2;
        c->cfg.akbps = ch > 2 ? 384 : 192;
    }
    // A copied AC-3 or E-AC-3 track has its description written from its first packet: a run whose first piece has
    // none (sound that starts late, or ends early and is sought past) could write no init. Such a track goes as AAC.
    if (c->a.in >= 0 && !c->cfg.aenc[0] && (c->v.in >= 0 || c->cfg.novideo) &&
        (c->a.ist->codecpar->codec_id == AV_CODEC_ID_AC3 || c->a.ist->codecpar->codec_id == AV_CODEC_ID_EAC3) &&
        !sound_covers(c)) {
        snprintf(c->cfg.aenc, sizeof c->cfg.aenc, "aac");
        c->cfg.ch = 2;
        c->cfg.akbps = 192;
    }
    cfg = &c->cfg;
    if (c->v.in >= 0 && cfg->venc[0]) {
        if (open_video_encoder(c, err, en) < 0) goto fail;
        // On the GPU where it decodes the stream: the encoder's VA-API device, else the one named (an NVENC or
        // software encode on a machine whose GPU still decodes); in software when none opens.
#ifdef __linux__
        if (!c->hw_dev && cfg->device[0] &&
            av_hwdevice_ctx_create(&c->hw_dev, AV_HWDEVICE_TYPE_VAAPI, cfg->device, NULL, 0) < 0)
            c->hw_dev = NULL;
#endif
        if (open_decoder(c->v.ist, c->hw_dev, &c->v.dec, err, en) < 0) goto fail;
    }
    if (c->a.in >= 0 && cfg->aenc[0]) {
        if (open_decoder(c->a.ist, NULL, &c->a.dec, err, en) < 0) goto fail;
        if (open_sound_encoder(c, err, en) < 0) goto fail;
    }
    if (open_muxer(c, err, en) < 0) goto fail;
    return c;
fail:
    luch_conv_close(c);
    return NULL;
}

int luch_conv_init(LuchConv *c, const uint8_t **data, size_t *len) {
    *data = c->init;
    *len = c->init_len;
    return 0;
}

static void reset_lane(Lane *l) {
    drop_all(l);
    l->done = 0;
    l->started = 0;
    l->frame_n = 0;
    if (l->dec) avcodec_flush_buffers(l->dec);
    if (l->fifo) av_audio_fifo_reset(l->fifo);
}

int luch_conv_seek(LuchConv *c, double start, char *err, size_t en) {
    c->start = start;
    c->eof = 0;
    reset_lane(&c->v);
    reset_lane(&c->a);
    shown_free(&c->shown);
    if (c->s_dec) avcodec_flush_buffers(c->s_dec);
    // Encoders keep frames inside; a new run starts them afresh so its first picture is a keyframe at `start`.
    if (c->v.enc) {
        AVCodecContext *old = c->v.enc;
        c->v.enc = NULL;
        avcodec_free_context(&old);
        av_frame_free(&c->sframe);
        av_buffer_unref(&c->v.hw_frames);
        if (open_video_encoder(c, err, en) < 0) return -1;
        c->v.next_force = AV_NOPTS_VALUE;
    }
    if (c->a.enc) {
        AVCodecContext *old = c->a.enc;
        c->a.enc = NULL;
        avcodec_free_context(&old);
        swr_free(&c->a.swr);
        av_audio_fifo_free(c->a.fifo);
        c->a.fifo = NULL;
        if (open_sound_encoder(c, err, en) < 0) return -1;
    }
    int r = open_muxer(c, err, en);
    if (r < 0) return r;
    c->v.in_t = c->a.in_t = c->last_end = -1e9;
    if (start <= 0) {
        r = av_seek_frame(c->ic, -1, 0, AVSEEK_FLAG_BACKWARD);
        if (r < 0) r = avformat_seek_file(c->ic, -1, INT64_MIN, 0, 0, 0);
        return 0;  // an input that cannot seek is read from where it is: its start
    }
    // A little before the start, the keyframe at or before it: the run's own first keyframe (a copied picture) or
    // the pictures the decoder needs before it are then read, whichever way the container seeks.
    int64_t ts = (int64_t)((start - SEEK_BACK + c->origin) * AV_TIME_BASE);
    if (ts < 0) ts = 0;
    if (c->v.in < 0 && c->seek_st >= 0) {
        int64_t st = av_rescale_q(ts, AV_TIME_BASE_Q, c->ic->streams[c->seek_st]->time_base);
        r = avformat_seek_file(c->ic, c->seek_st, INT64_MIN, st, st, 0);
        if (r >= 0) return 0;
    }
    r = avformat_seek_file(c->ic, -1, INT64_MIN, ts, ts, 0);
    if (r < 0) r = av_seek_frame(c->ic, -1, ts, AVSEEK_FLAG_BACKWARD);
    if (r < 0 && start > 0) { say(err, en, "seek", r); return r; }
    return 0;
}

// Encoded packets out of `l->enc` into its lane.
static void drain_encoder(LuchConv *c, Lane *l) {
    while (avcodec_receive_packet(l->enc, c->pkt) >= 0) {
        push(l, c->pkt, l->enc->time_base, c->origin);
        av_packet_unref(c->pkt);
    }
}

// HDR to SDR (an HDR10 or HLG picture re-encoded in 8 bits, for a screen that shows no HDR): linear light from PQ or
// HLG, its highlights rolled off (extended Reinhard, the picture's peak to SDR white, HDR's reference white of 203
// nits a little under it), BT.2020's colours into BT.709's, then BT.709's 2.4 gamma. The same tables on every sender.
#define TM_IN 4096   // the input table's steps (12 bits of each 16-bit channel)
#define TM_OUT 4096  // the output gamma's steps over 0..1
typedef struct Tonemap {
    int trc;              // the source's transfer: AVCOL_TRC_SMPTE2084 or AVCOL_TRC_ARIB_STD_B67
    float lin[TM_IN];     // code (12 bits) to linear light, in units of 203 nits
    uint16_t gam[TM_OUT + 1];  // sqrt(linear) 0..1 to 16-bit BT.709 gamma
    float peak;           // the picture's peak in units of 203 nits
} Tonemap;

static double pq_to_nits(double e) {
    const double m1 = 0.1593017578125, m2 = 78.84375, c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875;
    double p = pow(e, 1 / m2);
    double n = p - c1 > 0 ? p - c1 : 0;
    return 10000 * pow(n / (c2 - c3 * p), 1 / m1);
}

static double hlg_to_nits(double e) {
    // HLG's inverse OETF, then its OOTF for a 1000-nit display (gamma 1.2, on each channel: close enough here).
    const double a = 0.17883277, b = 0.28466892, cc = 0.55991073;
    double s = e <= 0.5 ? e * e / 3 : (exp((e - cc) / a) + b) / 12;
    return 1000 * pow(s, 1.2);
}

static void tonemap_init(Tonemap *t, int trc, double peak_nits) {
    t->trc = trc;
    for (int i = 0; i < TM_IN; i++) {
        double e = (i + 0.5) / TM_IN;
        t->lin[i] = (float)((trc == AVCOL_TRC_ARIB_STD_B67 ? hlg_to_nits(e) : pq_to_nits(e)) / 203.0);
    }
    t->peak = (float)((peak_nits > 0 ? peak_nits : 1000) / 203.0);
    if (t->peak < 1) t->peak = 1;
    // Indexed by the square root of linear light: the gamma's steepness near black gets the table's steps.
    for (int i = 0; i <= TM_OUT; i++) {
        double v = (double)i / TM_OUT;
        t->gam[i] = (uint16_t)lrint(65535 * pow(v * v, 1 / 2.4));
    }
}

// One pixel, 16-bit BT.2020 RGB coded in PQ or HLG to 16-bit BT.709 SDR RGB.
static void tonemap_px(const Tonemap *t, uint16_t *px) {
    float r = t->lin[px[0] >> 4], g = t->lin[px[1] >> 4], b = t->lin[px[2] >> 4];
    // Its brightest channel rolled off; the others kept in proportion (no hue shift).
    float m = r > g ? (r > b ? r : b) : (g > b ? g : b);
    if (m > 0) {
        float p2 = t->peak * t->peak;
        float k = (1 + m / p2) / (1 + m);
        r *= k, g *= k, b *= k;
    }
    // BT.2020 to BT.709 (ITU-R BT.2087), then out of gamut clipped.
    float o[3] = {1.660491f * r - 0.587641f * g - 0.072850f * b, -0.124550f * r + 1.132900f * g - 0.008349f * b,
                  -0.018151f * r - 0.100579f * g + 1.118730f * b};
    for (int i = 0; i < 3; i++) {
        float v = o[i] < 0 ? 0 : o[i] > 1 ? 1 : o[i];
        px[i] = t->gam[(int)(sqrtf(v) * TM_OUT + 0.5f)];
    }
}

// For a test: the tone map of one 16-bit BT.2020 pixel (`trc` 16: PQ, 18: HLG) to 16-bit BT.709 SDR.
void luch_conv_tonemap_px(int trc, double peak_nits, uint16_t px[3]) {
    static Tonemap t;
    tonemap_init(&t, trc, peak_nits);
    tonemap_px(&t, px);
}

static int is_hdr_trc(int trc) { return trc == AVCOL_TRC_SMPTE2084 || trc == AVCOL_TRC_ARIB_STD_B67; }

// The picture's peak in nits: its content light level, else its mastering display's, else 1000.
static double peak_of(const AVStream *st) {
    const AVCodecParameters *p = st->codecpar;
    const AVPacketSideData *cll =
        av_packet_side_data_get(p->coded_side_data, p->nb_coded_side_data, AV_PKT_DATA_CONTENT_LIGHT_LEVEL);
    if (cll && ((const AVContentLightMetadata *)cll->data)->MaxCLL > 0)
        return ((const AVContentLightMetadata *)cll->data)->MaxCLL;
    const AVPacketSideData *md =
        av_packet_side_data_get(p->coded_side_data, p->nb_coded_side_data, AV_PKT_DATA_MASTERING_DISPLAY_METADATA);
    if (md) {
        const AVMasteringDisplayMetadata *m = (const AVMasteringDisplayMetadata *)md->data;
        if (m->has_luminance && av_q2d(m->max_luminance) > 0) return av_q2d(m->max_luminance);
    }
    return 1000;
}

// `f` into `sf` (the encoder's format and size) through RGB, tone-mapped: an HDR picture going out in 8 bits.
static int scale_tonemapped(LuchConv *c, AVFrame *f, AVFrame *sf) {
    Lane *l = &c->v;
    LuchConvCfg *g = &c->cfg;
    if (!c->tm || c->tm->trc != (int)f->color_trc) {
        if (!c->tm) c->tm = malloc(sizeof *c->tm);
        if (!c->tm) return -1;
        tonemap_init(c->tm, f->color_trc, peak_of(l->ist));
    }
    if (!l->rgb) {
        l->rgb = av_frame_alloc();
        l->rgb->format = AV_PIX_FMT_RGB48LE;
        l->rgb->width = g->w;
        l->rgb->height = g->h;
        if (av_frame_get_buffer(l->rgb, 0) < 0) { av_frame_free(&l->rgb); return -1; }
    }
    l->sws = sws_getCachedContext(l->sws, f->width, f->height, f->format, g->w, g->h, AV_PIX_FMT_RGB48LE,
                                  SWS_BILINEAR, NULL, NULL, NULL);
    l->sws_out = sws_getCachedContext(l->sws_out, g->w, g->h, AV_PIX_FMT_RGB48LE, g->w, g->h, sf->format,
                                      SWS_POINT, NULL, NULL, NULL);
    if (!l->sws || !l->sws_out) return -1;
    // The source's matrix (BT.2020, its range) in; BT.709's, limited range, out.
    int in_full = f->color_range == AVCOL_RANGE_JPEG;
    sws_setColorspaceDetails(l->sws, sws_getCoefficients(SWS_CS_BT2020), in_full, sws_getCoefficients(SWS_CS_DEFAULT),
                             1, 0, 1 << 16, 1 << 16);
    sws_setColorspaceDetails(l->sws_out, sws_getCoefficients(SWS_CS_DEFAULT), 1, sws_getCoefficients(SWS_CS_ITU709),
                             0, 0, 1 << 16, 1 << 16);
    av_frame_make_writable(l->rgb);
    sws_scale(l->sws, (const uint8_t *const *)f->data, f->linesize, 0, f->height, l->rgb->data, l->rgb->linesize);
    for (int y = 0; y < g->h; y++) {
        uint16_t *row = (uint16_t *)(l->rgb->data[0] + (size_t)y * l->rgb->linesize[0]);
        for (int x = 0; x < g->w; x++) tonemap_px(c->tm, row + 3 * x);
    }
    sws_scale(l->sws_out, (const uint8_t *const *)l->rgb->data, l->rgb->linesize, 0, g->h, sf->data, sf->linesize);
    return 0;
}

// ---------------------------------------------------------------------------------------------------------------
// A picture subtitle track burnt in (PGS, DVD's, DVB's: no HLS player reads them): decoded beside the picture and
// its bitmaps blended into each picture after scaling, in the encoder's own format and colours.

typedef struct Shown {
    AVSubtitle sub;
    double start, end;  // seconds from the film's start; end INFINITY: until the next
    int (*pal)[256][4];  // each rect's palette in the picture's colours, made on its first picture
    int pal_key;         // the colours it was made for (bits, matrix, transfer)
    struct Shown *next;
} Shown;

static void shown_free(Shown **s) {
    while (*s) {
        Shown *n = (*s)->next;
        avsubtitle_free(&(*s)->sub);
        free((*s)->pal);
        free(*s);
        *s = n;
    }
}

// A subtitle colour (8-bit sRGB-like ARGB, as the decoders give their palettes) in the picture's code values: its
// matrix (BT.2020 or BT.709), and for an HDR picture kept in 10 bits its white at HDR's reference white, 203 nits,
// in PQ or HLG; limited range, `bits` deep.
static void sub_colour(uint32_t argb, int bits, int spc, int trc, int yuva[4]) {
    double rgb[3] = {(argb >> 16 & 255) / 255.0, (argb >> 8 & 255) / 255.0, (argb & 255) / 255.0};
    if (trc == AVCOL_TRC_SMPTE2084 || trc == AVCOL_TRC_ARIB_STD_B67) {
        double l[3];
        for (int i = 0; i < 3; i++) l[i] = pow(rgb[i], 2.4);
        // BT.709 into BT.2020 (BT.2087), at 203 nits.
        double w[3] = {0.627404 * l[0] + 0.329283 * l[1] + 0.043313 * l[2],
                       0.069097 * l[0] + 0.919540 * l[1] + 0.011362 * l[2],
                       0.016391 * l[0] + 0.088013 * l[1] + 0.895595 * l[2]};
        for (int i = 0; i < 3; i++) {
            double nits = w[i] * 203;
            if (trc == AVCOL_TRC_SMPTE2084) {
                const double m1 = 0.1593017578125, m2 = 78.84375, c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875;
                double y = pow(nits / 10000, m1);
                rgb[i] = pow((c1 + c2 * y) / (1 + c3 * y), m2);
            } else {
                // hlg_to_nits backwards: the OOTF of a 1000-nit display, then HLG's OETF.
                const double a = 0.17883277, b = 0.28466892, cc = 0.55991073;
                double sc = pow(nits / 1000, 1 / 1.2);
                rgb[i] = sc <= 1.0 / 12 ? sqrt(3 * sc) : a * log(12 * sc - b) + cc;
            }
        }
    }
    // The picture's matrix: BT.2020, BT.601 (SD) or BT.709.
    int sd = spc == AVCOL_SPC_BT470BG || spc == AVCOL_SPC_SMPTE170M;
    double kr = spc == AVCOL_SPC_BT2020_NCL ? 0.2627 : sd ? 0.299 : 0.2126;
    double kb = spc == AVCOL_SPC_BT2020_NCL ? 0.0593 : sd ? 0.114 : 0.0722;
    double y = kr * rgb[0] + (1 - kr - kb) * rgb[1] + kb * rgb[2];
    double u = (rgb[2] - y) / (2 * (1 - kb)), v = (rgb[0] - y) / (2 * (1 - kr));
    double k = 1 << (bits - 8);
    yuva[0] = (int)lrint((16 + 219 * y) * k);
    yuva[1] = (int)lrint((128 + 224 * u) * k);
    yuva[2] = (int)lrint((128 + 224 * v) * k);
    yuva[3] = argb >> 24;
}

// A sample of plane `p` (0: Y; 1, 2: U, V) of a yuv420p, nv12 or p010 picture, read or written.
static uint8_t *sample(AVFrame *f, int p, int x, int y, int *wide) {
    *wide = f->format == AV_PIX_FMT_P010LE;
    int semi = f->format != AV_PIX_FMT_YUV420P;
    int plane = p == 0 ? 0 : semi ? 1 : p;
    int col = p == 0 || !semi ? x : 2 * x + (p - 1);
    return f->data[plane] + (size_t)y * f->linesize[plane] + (size_t)col * (*wide ? 2 : 1);
}

static int get_s(AVFrame *f, int p, int x, int y) {
    int wide;
    uint8_t *s = sample(f, p, x, y, &wide);
    return wide ? (s[0] | s[1] << 8) >> 6 : s[0];
}

static void put_s(AVFrame *f, int p, int x, int y, int v) {
    int wide;
    uint8_t *s = sample(f, p, x, y, &wide);
    if (wide) { v <<= 6; s[0] = v & 255; s[1] = v >> 8; }
    else s[0] = (uint8_t)v;
}

// Where a bitmap lands in a picture: the canvas fitted in whole by `s`, from (ox, oy); the pixels it covers.
typedef struct Place {
    const AVSubtitleRect *r;
    double sx, sy, ox, oy;  // a canvas pixel's size in the picture, and where the canvas starts
    int x0, y0, x1, y1, nc;
} Place;

// The palette entry under picture pixel (x, y): the nearest of the bitmap; -1 outside it.
static int entry_at(const Place *p, int x, int y) {
    if (x < p->x0 || x >= p->x1 || y < p->y0 || y >= p->y1) return -1;
    const AVSubtitleRect *r = p->r;
    int sx = (int)((x + 0.5 - p->ox) / p->sx) - r->x, sy = (int)((y + 0.5 - p->oy) / p->sy) - r->y;
    if (sx < 0 || sy < 0 || sx >= r->w || sy >= r->h) return -1;
    int i = r->data[0][(size_t)sy * r->linesize[0] + sx];
    return i < p->nc ? i : -1;
}

// Its palette (rect `r`'s colours) in the picture's colours, into `pal`.
static void rect_palette(const AVSubtitleRect *r, int bits, int spc, int trc, int pal[256][4]) {
    int nc = r->nb_colors > 256 ? 256 : r->nb_colors;
    for (int i = 0; i < nc && r->data[1]; i++) sub_colour(((const uint32_t *)r->data[1])[i], bits, spc, trc, pal[i]);
}

// One bitmap of a canvas `cw`x`ch` of pixels `par` as wide as high (a DVD's anamorphic ones) into `f`: the canvas
// fitted into the picture whole (its shape kept, centred: a film cropped of its black bars still shows lines placed
// in them), alpha-blended; the chroma of each 2x2 block by the mean of its four.
static void blend_rect(AVFrame *f, const AVSubtitleRect *r, int cw, int ch, double par, int pal[256][4]) {
    if (r->type != SUBTITLE_BITMAP || !r->data[0] || !r->data[1] || r->w <= 0 || r->h <= 0 || cw <= 0 || ch <= 0) return;
    if (!(par > 0)) par = 1;
    Place p = {.r = r, .nc = r->nb_colors > 256 ? 256 : r->nb_colors};
    p.sy = fmin(f->width / (cw * par), f->height / (double)ch);
    p.sx = p.sy * par;
    p.ox = (f->width - cw * p.sx) / 2;
    p.oy = (f->height - ch * p.sy) / 2;
    p.x0 = (int)lrint(p.ox + r->x * p.sx);
    p.y0 = (int)lrint(p.oy + r->y * p.sy);
    p.x1 = (int)lrint(p.ox + (r->x + r->w) * p.sx);
    p.y1 = (int)lrint(p.oy + (r->y + r->h) * p.sy);
    if (p.x0 < 0) p.x0 = 0;
    if (p.y0 < 0) p.y0 = 0;
    if (p.x1 > f->width) p.x1 = f->width;
    if (p.y1 > f->height) p.y1 = f->height;
    for (int y = p.y0; y < p.y1; y++)
        for (int x = p.x0; x < p.x1; x++) {
            int i = entry_at(&p, x, y);
            if (i < 0 || !pal[i][3]) continue;
            int a = pal[i][3];
            put_s(f, 0, x, y, (get_s(f, 0, x, y) * (255 - a) + pal[i][0] * a + 127) / 255);
        }
    for (int cy = p.y0 / 2; cy < (p.y1 + 1) / 2; cy++)
        for (int cx = p.x0 / 2; cx < (p.x1 + 1) / 2; cx++) {
            int sa = 0, su = 0, sv = 0;
            for (int k = 0; k < 4; k++) {
                int i = entry_at(&p, 2 * cx + (k & 1), 2 * cy + (k >> 1));
                if (i < 0) continue;
                sa += pal[i][3];
                su += pal[i][3] * pal[i][1];
                sv += pal[i][3] * pal[i][2];
            }
            if (!sa) continue;
            put_s(f, 1, cx, cy, (get_s(f, 1, cx, cy) * (1020 - sa) + su + 510) / 1020);
            put_s(f, 2, cx, cy, (get_s(f, 2, cx, cy) * (1020 - sa) + sv + 510) / 1020);
        }
}

void luch_conv_blend_test(int fmt, int trc, int out[4]) {
    AVFrame *f = av_frame_alloc();
    f->format = fmt == 0 ? AV_PIX_FMT_YUV420P : fmt == 1 ? AV_PIX_FMT_NV12 : AV_PIX_FMT_P010LE;
    f->width = f->height = 64;
    av_frame_get_buffer(f, 0);
    int bits = fmt == 2 ? 10 : 8;
    for (int y = 0; y < 64; y++)
        for (int x = 0; x < 64; x++) put_s(f, 0, x, y, 16 << (bits - 8));
    for (int y = 0; y < 32; y++)
        for (int x = 0; x < 32; x++) { put_s(f, 1, x, y, 128 << (bits - 8)); put_s(f, 2, x, y, 128 << (bits - 8)); }
    uint8_t idx[16 * 16];
    memset(idx, 1, sizeof idx);
    uint32_t pal[2] = {0, 0xFFFFFFFF};
    AVSubtitleRect r = {.x = 32, .y = 32, .w = 16, .h = 16, .nb_colors = 2, .type = SUBTITLE_BITMAP};
    r.data[0] = idx;
    r.linesize[0] = 16;
    r.data[1] = (uint8_t *)pal;
    int p[256][4];
    rect_palette(&r, bits, trc == 1 ? AVCOL_SPC_BT709 : AVCOL_SPC_BT2020_NCL, trc, p);
    blend_rect(f, &r, 128, 128, 1, p);
    out[0] = get_s(f, 0, 20, 20);
    out[1] = get_s(f, 1, 10, 10);
    out[2] = get_s(f, 2, 10, 10);
    out[3] = get_s(f, 0, 4, 4);
    av_frame_free(&f);
}

// A packet of the burnt-in track decoded: what it shows from when to when. A new one ends those before it (PGS says
// no end: the next display, empty or not, ends it); an empty one only ends them.
static void sub_packet(LuchConv *c, AVPacket *p) {
    AVSubtitle sub;
    int got = 0;
    if (avcodec_decode_subtitle2(c->s_dec, &sub, &got, p) < 0 || !got) return;
    int64_t ts = p->pts != AV_NOPTS_VALUE ? p->pts : p->dts;
    double t = ts == AV_NOPTS_VALUE ? c->v.in_t : ts * av_q2d(c->s_ist->time_base) - c->origin;
    double start = t + sub.start_display_time / 1000.0;
    double end = sub.end_display_time == 0 || sub.end_display_time == UINT32_MAX ? INFINITY
                                                                               : t + sub.end_display_time / 1000.0;
    Shown **at = &c->shown;
    for (; *at; at = &(*at)->next)
        if ((*at)->end > start) (*at)->end = start;
    if (!sub.num_rects) { avsubtitle_free(&sub); return; }
    Shown *s = calloc(1, sizeof *s);
    if (!s) { avsubtitle_free(&sub); return; }
    s->sub = sub;
    s->start = start;
    s->end = end;
    *at = s;
}

// What shows at `t` blended into `f` (the encoder's picture); what has ended let go of.
static void burn_subs(LuchConv *c, AVFrame *f, double t) {
    AVCodecParameters *sp = c->s_ist->codecpar, *vp = c->v.ist->codecpar;
    int cw = c->s_dec->width > 0 ? c->s_dec->width : sp->width > 0 ? sp->width : vp->width;
    int ch = c->s_dec->height > 0 ? c->s_dec->height : sp->height > 0 ? sp->height : vp->height;
    // A canvas the size of an anamorphic picture's (a DVD's) has its pixels' shape.
    double par = cw == vp->width && ch == vp->height && vp->sample_aspect_ratio.num > 0 && vp->sample_aspect_ratio.den > 0
                     ? av_q2d(vp->sample_aspect_ratio)
                     : 1;
    for (Shown **at = &c->shown; *at;) {
        Shown *s = *at;
        if (s->end <= t - 1) {  // ended (a second's room for pictures out of order)
            *at = s->next;
            avsubtitle_free(&s->sub);
            free(s->pal);
            free(s);
            continue;
        }
        if (s->start <= t + EDGE && t < s->end) {
            // The picture's depth from its own format: P010's 10 bits, else 8.
            int bits = f->format == AV_PIX_FMT_P010LE ? 10 : 8, spc = c->v.enc->colorspace, trc = c->v.enc->color_trc;
            int key = bits | spc << 8 | trc << 16;
            if (!s->pal || s->pal_key != key) {
                free(s->pal);
                s->pal = calloc(s->sub.num_rects, sizeof *s->pal);
                for (unsigned i = 0; s->pal && i < s->sub.num_rects; i++)
                    rect_palette(s->sub.rects[i], bits, spc, trc, s->pal[i]);
                s->pal_key = key;
            }
            for (unsigned i = 0; s->pal && i < s->sub.num_rects; i++) blend_rect(f, s->sub.rects[i], cw, ch, par, s->pal[i]);
        }
        at = &s->next;
    }
}

static void encode_picture(LuchConv *c, AVFrame *f) {
    Lane *l = &c->v;
    LuchConvCfg *g = &c->cfg;
    AVRational tb = l->ist->time_base;
    int64_t pts = f->best_effort_timestamp != AV_NOPTS_VALUE ? f->best_effort_timestamp : f->pts;
    if (pts == AV_NOPTS_VALUE) return;
    double t = pts * av_q2d(tb) - c->origin;
    if (t < c->start - EDGE) return;  // before this run's first piece
    // A halved rate keeps every other picture.
    double src_fps = av_q2d(l->ist->avg_frame_rate.num ? l->ist->avg_frame_rate : l->ist->r_frame_rate);
    if (g->fps > 0 && src_fps > g->fps * 1.5 && (l->frame_n++ % 2)) return;
    // Decoded on the GPU: read back for scaling (NV12, or P010 for 10 bits), the encoder's upload after as for any.
    AVFrame *down = NULL;
    if (f->format == AV_PIX_FMT_VAAPI) {
        down = av_frame_alloc();
        if (!down || av_hwframe_transfer_data(down, f, 0) < 0 || av_frame_copy_props(down, f) < 0) {
            av_frame_free(&down);
            // A driver that decodes but will not give the picture back: the processor decodes from here on.
            if (!l->gpu_failed) fprintf(stderr, "[conv] %s: the GPU's picture cannot be read back; decoding on the processor\n",
                                        l->dec->codec->name);
            l->gpu_failed = 1;
            return;
        }
        if (!l->gpu_said) fprintf(stderr, "[conv] %s decoded on the GPU (VA-API)\n", l->dec->codec->name);
        l->gpu_said = 1;
        f = down;
    }
    AVFrame *sf = c->sframe;
    av_frame_make_writable(sf);
    int ok;
    if (g->bits <= 8 && is_hdr_trc(f->color_trc != AVCOL_TRC_UNSPECIFIED ? f->color_trc : l->ist->codecpar->color_trc)) {
        if (f->color_trc == AVCOL_TRC_UNSPECIFIED) f->color_trc = l->ist->codecpar->color_trc;
        ok = scale_tonemapped(c, f, sf) == 0;
    } else {
        // Rebuilt when the source's size or format changes midway (a recording's channel change).
        l->sws = sws_getCachedContext(l->sws, f->width, f->height, f->format, g->w, g->h, sf->format, SWS_BILINEAR,
                                      NULL, NULL, NULL);
        if (l->sws) sws_scale(l->sws, (const uint8_t *const *)f->data, f->linesize, 0, f->height, sf->data, sf->linesize);
        ok = l->sws != NULL;
    }
    av_frame_free(&down);
    if (!ok) return;
    if (c->s_dec) burn_subs(c, sf, t);
    AVFrame *in = sf;
    AVFrame *hw = NULL;
    if (l->hw_frames) {
        hw = av_frame_alloc();
        if (av_hwframe_get_buffer(l->hw_frames, hw, 0) < 0 || av_hwframe_transfer_data(hw, sf, 0) < 0) {
            av_frame_free(&hw);
            return;
        }
        in = hw;
    }
    in->pts = pts;
    // Each piece starts with a keyframe: the first picture at or past the next boundary.
    if (l->next_force == AV_NOPTS_VALUE || pts >= l->next_force) {
        in->pict_type = AV_PICTURE_TYPE_I;
        int64_t k = (int64_t)floor((t + 1e-6) / g->seg) + 1;
        l->next_force = (int64_t)lrint((k * g->seg + c->origin) / av_q2d(tb));
    } else {
        in->pict_type = AV_PICTURE_TYPE_NONE;
    }
    in->color_primaries = l->enc->color_primaries;
    in->color_trc = l->enc->color_trc;
    in->colorspace = l->enc->colorspace;
    if (avcodec_send_frame(l->enc, in) >= 0) drain_encoder(c, l);
    av_frame_free(&hw);
}

static void encode_sound(LuchConv *c, AVFrame *f, int flush) {
    Lane *l = &c->a;
    AVCodecContext *e = l->enc;
    if (f) {
        int64_t pts = f->best_effort_timestamp != AV_NOPTS_VALUE ? f->best_effort_timestamp : f->pts;
        double t = pts == AV_NOPTS_VALUE ? c->start : pts * av_q2d(l->ist->time_base) - c->origin;
        double end = t + f->nb_samples / (double)f->sample_rate;
        if (end <= c->start) return;
        if (!l->started) {
            // The encoder's priming (initial_padding) comes out before the first sample: counted from there, its
            // first packet is at the run's time, never before the piece it belongs to.
            l->started = 1;
            l->next_pts = (int64_t)llrint((t + c->origin) * e->sample_rate) + e->initial_padding;
        }
        int max = swr_get_out_samples(l->swr, f->nb_samples);
        uint8_t **out = NULL;
        av_samples_alloc_array_and_samples(&out, NULL, e->ch_layout.nb_channels, max, e->sample_fmt, 0);
        int n = swr_convert(l->swr, out, max, (const uint8_t **)f->extended_data, f->nb_samples);
        if (n > 0) av_audio_fifo_write(l->fifo, (void **)out, n);
        if (out) av_freep(&out[0]);
        av_freep(&out);
    }
    int size = e->frame_size > 0 ? e->frame_size : 1024;
    while (av_audio_fifo_size(l->fifo) >= size || (flush && av_audio_fifo_size(l->fifo) > 0)) {
        AVFrame *ef = av_frame_alloc();
        ef->nb_samples = size;
        ef->format = e->sample_fmt;
        av_channel_layout_copy(&ef->ch_layout, &e->ch_layout);
        ef->sample_rate = e->sample_rate;
        av_frame_get_buffer(ef, 0);
        int got = av_audio_fifo_read(l->fifo, (void **)ef->data, size);
        if (got < size)
            av_samples_set_silence(ef->data, got, size - got, e->ch_layout.nb_channels, e->sample_fmt);
        ef->pts = l->next_pts;
        l->next_pts += size;
        if (avcodec_send_frame(e, ef) >= 0) drain_encoder(c, l);
        av_frame_free(&ef);
    }
    if (flush) {
        avcodec_send_frame(e, NULL);
        drain_encoder(c, l);
    }
}

static void decode(LuchConv *c, Lane *l, AVPacket *p) {
    // The GPU failed it: a decoder on the processor instead, taking up at the next keyframe.
    if (l->gpu_failed == 1 && l->dec->hw_device_ctx) {
        AVCodecContext *sw = NULL;
        char e[64];
        if (open_decoder(l->ist, NULL, &sw, e, sizeof e) >= 0) {
            avcodec_free_context(&l->dec);
            l->dec = sw;
        }
        l->gpu_failed = 2;
    }
    if (avcodec_send_packet(l->dec, p) < 0 && p) return;
    while (avcodec_receive_frame(l->dec, c->frame) >= 0) {
        if (l == &c->v) encode_picture(c, c->frame);
        else encode_sound(c, c->frame, 0);
        av_frame_unref(c->frame);
    }
}

// One step: one packet read and passed on (copied into its lane, or decoded and encoded); at the end, everything
// held inside the decoders and encoders flushed out.
static void pump(LuchConv *c) {
    int r = av_read_frame(c->ic, c->pkt);
    if (r < 0) {
        c->eof = 1;
        if (c->v.dec) {
            decode(c, &c->v, NULL);
            avcodec_send_frame(c->v.enc, NULL);
            drain_encoder(c, &c->v);
        }
        if (c->a.dec) {
            decode(c, &c->a, NULL);
            encode_sound(c, NULL, 1);
        }
        c->v.done = c->a.done = 1;
        return;
    }
    if (c->pkt->stream_index == c->s_in) {
        sub_packet(c, c->pkt);
        av_packet_unref(c->pkt);
        return;
    }
    Lane *l = c->pkt->stream_index == c->v.in ? &c->v : c->pkt->stream_index == c->a.in ? &c->a : NULL;
    if (l) {
        int64_t rt = c->pkt->dts != AV_NOPTS_VALUE ? c->pkt->dts : c->pkt->pts;
        if (rt != AV_NOPTS_VALUE) {
            double t = rt * av_q2d(l->ist->time_base) - c->origin;
            if (t > l->in_t) l->in_t = t;
        }
        if (l->dec) {
            decode(c, l, c->pkt);
        } else {
            int64_t ts = c->pkt->pts != AV_NOPTS_VALUE ? c->pkt->pts : c->pkt->dts;
            double t = ts == AV_NOPTS_VALUE ? c->start : ts * av_q2d(l->ist->time_base) - c->origin;
            // A copied picture starts at this run's first keyframe at or past its start; a copied sound at the
            // start's time.
            if (!l->started) {
                if (l == &c->v ? (c->pkt->flags & AV_PKT_FLAG_KEY) && t >= c->start - c->tol : t >= c->start - EDGE)
                    l->started = 1;
            }
            if (l->started) push(l, c->pkt, l->ist->time_base, c->origin);
        }
    }
    av_packet_unref(c->pkt);
}

// How many of the lane's packets go before `end`: a copied picture's run ends at the first keyframe at or past it
// (less the tolerance); anything else at the first packet at or past it.
static int count_before(LuchConv *c, Lane *l, double end, int *found) {
    int n = 0;
    *found = 0;
    int copied_video = l == &c->v && !l->enc;
    for (Out *o = l->head; o; o = o->next, n++) {
        int boundary = copied_video ? (o->pkt->flags & AV_PKT_FLAG_KEY) && o->t >= end - c->tol
                                    : o->t >= end - EDGE;
        if (boundary) {
            *found = 1;
            return n;
        }
    }
    return n;
}

int luch_conv_piece(LuchConv *c, double end, const uint8_t **data, size_t *len, char *err, size_t en) {
    Lane *lanes[2] = {&c->v, &c->a};
    // Read on until each lane has a packet of the next piece (or the file ends).
    for (int guard = 0; guard < 2000000; guard++) {
        int ready = 1;
        for (int i = 0; i < 2; i++) {
            Lane *l = lanes[i];
            if (l->in < 0 || l->done) continue;
            int found;
            count_before(c, l, end, &found);
            // A lane with nothing past the boundary whose own input has not reached it either, while the other lane's
            // output is well past it (its stream ended early, or has a gap), holds nothing back: the rest is not read
            // into memory waiting for it. A lane whose input is past the boundary still has it inside its decoder
            // or encoder, and is read on.
            if (!found) {
                Lane *o = lanes[1 - i];
                int starved = l->in_t < end && o->in >= 0 && o->tail && o->tail->t >= end + LANE_AHEAD;
                if (!starved) ready = 0;
            }
        }
        if (ready || c->eof) break;
        pump(c);
    }
    // Write each lane's packets before the boundary, interleaved by time.
    int left[2];
    for (int i = 0; i < 2; i++) {
        int found;
        left[i] = lanes[i]->in < 0 ? 0 : count_before(c, lanes[i], end, &found);
    }
    // Sound that comes late (MPEG-TS hands over a stream's last packets only at its end) and belongs to a piece
    // already made is dropped, not put into this one.
    if (c->last_end > -1e8)
        while (c->a.head && left[1] > 0 && c->a.head->t < c->last_end - EDGE) {
            Out *o = c->a.head;
            c->a.head = o->next;
            if (!c->a.head) c->a.tail = NULL;
            left[1]--;
            av_packet_free(&o->pkt);
            free(o);
        }
    c->last_end = end;
    c->len = 0;
    c->failed = 0;
    int wrote = 0;
    // Every piece's tfdt is its first packet's own time, not the sum of the durations before it (which drifts by
    // the milliseconds a Matroska file rounds to): a piece made after a seek then starts at the same time.
    av_opt_set(c->oc->priv_data, "movflags", "+frag_discont", 0);
    for (;;) {
        Lane *pick = NULL;
        int pi = -1;
        for (int i = 0; i < 2; i++)
            if (left[i] > 0 && (!pick || lanes[i]->head->t < pick->head->t)) { pick = lanes[i]; pi = i; }
        if (!pick) break;
        Out *o = pick->head;
        pick->head = o->next;
        if (!pick->head) pick->tail = NULL;
        left[pi]--;
        AVPacket *p = o->pkt;
        AVRational tb = pick->enc ? pick->enc->time_base : pick->ist->time_base;
        p->stream_index = pick->out;
        // Every time moved on by the same shift less the input's own start: a picture decoded before its first
        // shown one (B-frames) never has a time below zero, which tfdt cannot say; the player counts from the
        // first piece it loads, so the shift is the same everywhere and seen nowhere.
        int64_t shift = av_rescale_q((int64_t)((LUCH_CONV_SHIFT - c->origin) * AV_TIME_BASE), AV_TIME_BASE_Q, tb);
        if (p->pts != AV_NOPTS_VALUE) p->pts += shift;
        if (p->dts != AV_NOPTS_VALUE) p->dts += shift;
        av_packet_rescale_ts(p, tb, c->oc->streams[pick->out]->time_base);
        p->pos = -1;
        int r = av_write_frame(c->oc, p);
        if (r < 0) { say(err, en, "write", r); c->failed = 1; }
        else wrote++;
        av_packet_free(&o->pkt);
        free(o);
    }
    if (wrote) {
        int r = av_write_frame(c->oc, NULL);  // the fragment: moof + mdat
        avio_flush(c->oc->pb);
        // A run's first flush writes only ftyp and moov (delay_moov); its packets go with the next.
        if (r >= 0 && split_init(c) == c->len) {
            r = av_write_frame(c->oc, NULL);
            avio_flush(c->oc->pb);
        }
        if (r < 0) { say(err, en, "fragment", r); return -1; }
    }
    size_t from = split_init(c);
    *data = c->buf + from;
    *len = c->len - from;
    if (c->failed) return -1;
    int more = !c->eof;
    for (int i = 0; i < 2; i++) more |= lanes[i]->head != NULL;
    return more ? 0 : 1;
}

void luch_conv_close(LuchConv *c) {
    if (!c) return;
    Lane *lanes[2] = {&c->v, &c->a};
    for (int i = 0; i < 2; i++) {
        Lane *l = lanes[i];
        drop_all(l);
        avcodec_free_context(&l->dec);
        avcodec_free_context(&l->enc);
        sws_freeContext(l->sws);
        sws_freeContext(l->sws_out);
        av_frame_free(&l->rgb);
        swr_free(&l->swr);
        if (l->fifo) av_audio_fifo_free(l->fifo);
        av_buffer_unref(&l->hw_frames);
    }
    if (c->oc) {
        if (c->oc->pb) av_freep(&c->oc->pb->buffer);
        if (c->oc->pb) avio_context_free(&c->oc->pb);
        avformat_free_context(c->oc);
    }
    shown_free(&c->shown);
    avcodec_free_context(&c->s_dec);
    close_input(&c->ic);
    av_packet_free(&c->pkt);
    av_frame_free(&c->frame);
    av_frame_free(&c->sframe);
    av_buffer_unref(&c->hw_dev);
    free(c->buf);
    free(c->init);
    free(c->tm);
    free(c);
}

// Whether this build of FFmpeg has the encoder `name` (and could open it at 1280x720: hardware may be missing).
int luch_conv_has_encoder(const char *name) { return avcodec_find_encoder_by_name(name) != NULL; }

/* Whether the encoder `name` opens here for `bits` (8, or 10: HDR kept): a hardware one built in may have no device,
   driver or 10-bit profile behind it. A 720p encoder made as open_video_encoder makes it (on the VA-API render node
   `device` for a VA-API one, NULL its default), then let go. */
int luch_conv_encoder_opens(const char *name, const char *device, int bits) {
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec) return 0;
    AVCodecContext *e = avcodec_alloc_context3(codec);
    if (!e) return 0;
    e->width = 1280;
    e->height = 720;
    e->framerate = (AVRational){30, 1};
    e->time_base = (AVRational){1, 30};
    e->bit_rate = 4000000;
    e->max_b_frames = 0;
    if (bits > 8) {
        e->color_primaries = AVCOL_PRI_BT2020;
        e->color_trc = AVCOL_TRC_SMPTE2084;
        e->colorspace = AVCOL_SPC_BT2020_NCL;
    }
    enum AVPixelFormat sw = encoder_opts(e, name, bits);
    AVBufferRef *dev = NULL, *frames = NULL;
    // H.264 on the processor is made in 8 bits only (encoder_opts).
    int ok = bits <= 8 || (strcmp(name, "libx264") && strcmp(name, "libopenh264"));
    if (is_hw(name)) {
        ok = av_hwdevice_ctx_create(&dev, AV_HWDEVICE_TYPE_VAAPI, device && device[0] ? device : NULL, NULL, 0) >= 0 &&
             vaapi_frames(dev, e, sw, &frames) >= 0;
    } else {
        e->pix_fmt = sw;
    }
    // A software format the encoder does not take (10 bits on an 8-bit one) fails here.
    ok = ok && avcodec_open2(e, codec, NULL) >= 0;
    avcodec_free_context(&e);
    av_buffer_unref(&frames);
    av_buffer_unref(&dev);
    return ok;
}
