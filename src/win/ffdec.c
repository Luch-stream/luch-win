/* The receiver's decoder on FFmpeg (win/ffmpeg.rs is its Rust side): H.264, HEVC and AV1 decoded by the graphics card
 * through D3D11VA on the presenter's own D3D11 device, the picture coming out as a slice of a D3D11 texture array as
 * Media Foundation's did, or on the processor (FFmpeg's H.264 and HEVC, dav1d for AV1), the picture then copied into
 * a texture of the same kind. No reordering delay: AV_CODEC_FLAG_LOW_DELAY, one thread for the hardware, a picture
 * out the moment it is decoded. C rather than Rust bindings so that the compiler, not hand-copied layouts, knows
 * FFmpeg's structures. */

#define COBJMACROS
#include <stdio.h>
#include <string.h>

#include <d3d11.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/buffer.h>
#include <libavutil/imgutils.h>
#include <libavutil/macros.h>
#include <libavutil/pixdesc.h>

enum { LUCH_H264 = 0, LUCH_HEVC = 1, LUCH_AV1 = 2 };

typedef struct LuchDec {
    AVCodecContext *avctx;
    AVBufferRef *device;
    /* Pictures decoded on the processor go into this pool's textures. */
    AVBufferRef *upload;
    AVFrame *frame;
    AVFrame *nv12;
    /* The memory of `nv12`, a buffer per picture, of pictures pool_w x pool_h. */
    AVBufferPool *pool;
    int pool_w, pool_h;
    AVPacket *pkt;
    int hw;
    /* The hardware was asked for but the decoder chose the processor (get_format offered no D3D11). */
    int fell_back;
    long long sent, got;
    char name[96];
} LuchDec;

static void say(char *err, int len, const char *what, int code) {
    char buf[AV_ERROR_MAX_STRING_SIZE] = {0};
    if (code)
        av_strerror(code, buf, sizeof buf);
    snprintf(err, len, "%s%s%s", what, code ? ": " : "", buf);
}

static enum AVPixelFormat get_format(AVCodecContext *avctx, const enum AVPixelFormat *fmts) {
    LuchDec *d = avctx->opaque;
    const enum AVPixelFormat *p;
    if (d->hw) {
        for (p = fmts; *p != AV_PIX_FMT_NONE; p++)
            if (*p == AV_PIX_FMT_D3D11)
                return *p;
    }
    /* No D3D11VA for this stream (its profile, its size): the processor, for the codecs FFmpeg decodes there. */
    for (p = fmts; *p != AV_PIX_FMT_NONE; p++) {
        const AVPixFmtDescriptor *desc = av_pix_fmt_desc_get(*p);
        if (desc && !(desc->flags & AV_PIX_FMT_FLAG_HWACCEL)) {
            if (d->hw && !d->fell_back) {
                d->fell_back = 1;
                av_log(avctx, AV_LOG_WARNING, "no D3D11VA for this stream: decoding on the processor\n");
            }
            return *p;
        }
    }
    return AV_PIX_FMT_NONE;
}

static void quiet(void *ptr, int level, const char *fmt, va_list vl) {
    (void)ptr;
    if (level <= AV_LOG_WARNING) {
        char line[512];
        vsnprintf(line, sizeof line, fmt, vl);
        fprintf(stderr, "[luch-win] ffmpeg: %s", line);
    }
}

void luch_dec_close(LuchDec *d);

/* A decoder for `codec`: on the graphics card (`hw`, through `dev`, which must have video support) or on the
 * processor, its pictures copied into textures of `dev`, or with no `dev` kept in memory. NULL and the reason in
 * `err` when it cannot open. */
LuchDec *luch_dec_open(int codec, int hw, ID3D11Device *dev, char *err, int errlen) {
    const AVCodec *c;
    LuchDec *d;
    int r;
    av_log_set_callback(quiet);
    switch (codec) {
    case LUCH_H264: c = avcodec_find_decoder_by_name("h264"); break;
    case LUCH_HEVC: c = avcodec_find_decoder_by_name("hevc"); break;
    /* By name: the first decoder of AV_CODEC_ID_AV1 is dav1d. FFmpeg's own AV1 decoder only drives hardware; on the
     * processor it is dav1d. */
    case LUCH_AV1: c = avcodec_find_decoder_by_name(hw ? "av1" : "libdav1d"); break;
    default: c = NULL;
    }
    if (!c) {
        say(err, errlen, "no such decoder in this build", 0);
        return NULL;
    }
    d = av_mallocz(sizeof *d);
    if (!d) {
        say(err, errlen, "out of memory", 0);
        return NULL;
    }
    d->hw = hw;
    d->avctx = avcodec_alloc_context3(c);
    d->frame = av_frame_alloc();
    d->nv12 = av_frame_alloc();
    d->pkt = av_packet_alloc();
    /* No device: a device without the video interfaces FFmpeg's D3D11VA device needs (no graphics driver, WARP). The
     * processor decodes and the pictures stay in memory (luch_frame_planes). */
    if (dev)
        d->device = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    if (!d->avctx || !d->frame || !d->nv12 || !d->pkt || (dev && !d->device)) {
        say(err, errlen, "out of memory", 0);
        luch_dec_close(d);
        return NULL;
    }
    if (!dev && hw) {
        say(err, errlen, "the graphics card's decoder needs a device", 0);
        luch_dec_close(d);
        return NULL;
    }
    if (dev) {
        /* The presenter's device: FFmpeg takes a reference and finds the context and video interfaces itself. */
        AVD3D11VADeviceContext *dc = ((AVHWDeviceContext *)d->device->data)->hwctx;
        ID3D11Device_AddRef(dev);
        dc->device = dev;
        if ((r = av_hwdevice_ctx_init(d->device)) < 0) {
            say(err, errlen, "D3D11VA device", r);
            luch_dec_close(d);
            return NULL;
        }
    }
    d->avctx->opaque = d;
    d->avctx->get_format = get_format;
    d->avctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    if (hw) {
        d->avctx->hw_device_ctx = av_buffer_ref(d->device);
        /* One thread: frame threads would hold pictures back, and the card decodes anyway. */
        d->avctx->thread_count = 1;
        /* The presenter holds the newest picture while the decoder fills the next ones. */
        d->avctx->extra_hw_frames = 3;
    } else {
        /* Slice threads only: frame threads add a frame of delay each. dav1d keeps max_frame_delay 1 (LOW_DELAY)
         * and uses its threads within the frame. */
        d->avctx->thread_count = 0;
        d->avctx->thread_type = FF_THREAD_SLICE;
    }
    if ((r = avcodec_open2(d->avctx, c, NULL)) < 0) {
        say(err, errlen, "avcodec_open2", r);
        luch_dec_close(d);
        return NULL;
    }
    snprintf(d->name, sizeof d->name, "FFmpeg %s (%s)", c->name, hw ? "D3D11VA" : "processor");
    return d;
}

const char *luch_dec_name(LuchDec *d) { return d->name; }

/* 1 while the pictures come from the graphics card. */
int luch_dec_hw(LuchDec *d) { return d->hw && !d->fell_back; }

/* Pictures the decoder holds back: sent access units minus pictures out (0 for a stream without reordering). */
long long luch_dec_held(LuchDec *d) { return d->sent - d->got; }

/* One access unit in. 0, or the error in `err`. */
int luch_dec_send(LuchDec *d, const unsigned char *data, int len, int idr, char *err, int errlen) {
    int r;
    av_packet_unref(d->pkt);
    if ((r = av_new_packet(d->pkt, len)) < 0) {
        say(err, errlen, "av_new_packet", r);
        return r;
    }
    memcpy(d->pkt->data, data, len);
    if (idr)
        d->pkt->flags |= AV_PKT_FLAG_KEY;
    r = avcodec_send_packet(d->avctx, d->pkt);
    if (r == AVERROR(EAGAIN)) {
        /* Pictures still inside: the caller takes them first; this one is dropped. */
        say(err, errlen, "decoder full", r);
        return r;
    }
    if (r < 0) {
        say(err, errlen, "decode", r);
        return r;
    }
    d->sent++;
    return 0;
}

/* The pool the processor's pictures are copied into: NV12 textures the size of the picture, for the presenter. */
static int upload_pool(LuchDec *d, int w, int h, char *err, int errlen) {
    AVHWFramesContext *fc;
    AVD3D11VAFramesContext *dfc;
    int r;
    if (d->upload) {
        fc = (AVHWFramesContext *)d->upload->data;
        if (fc->width == w && fc->height == h)
            return 0;
        av_buffer_unref(&d->upload);
    }
    d->upload = av_hwframe_ctx_alloc(d->device);
    if (!d->upload) {
        say(err, errlen, "out of memory", 0);
        return AVERROR(ENOMEM);
    }
    fc = (AVHWFramesContext *)d->upload->data;
    fc->format = AV_PIX_FMT_D3D11;
    fc->sw_format = AV_PIX_FMT_NV12;
    fc->width = w;
    fc->height = h;
    fc->initial_pool_size = 4;
    dfc = fc->hwctx;
    /* As a decoder's own textures: what the video processor takes as input on every vendor. */
    dfc->BindFlags = D3D11_BIND_DECODER;
    if ((r = av_hwframe_ctx_init(d->upload)) < 0) {
        av_buffer_unref(&d->upload);
        say(err, errlen, "upload textures", r);
        return r;
    }
    return 0;
}

/* The processor's picture (any 8-bit 4:2:0 layout) as NV12 in `d->nv12`. Its memory comes from a pool of buffers
 * the picture's size: one still held (the previous picture kept in memory, luch_dec_receive) is let go and another
 * taken, never copied first as av_frame_make_writable would (every byte is overwritten here), and a buffer let go is
 * used again rather than allocated anew for each picture. */
static int to_nv12(LuchDec *d, const AVFrame *f, char *err, int errlen) {
    int x, y, cw, ch;
    if (!av_frame_is_writable(d->nv12) || d->nv12->width != f->width || d->nv12->height != f->height) {
        /* Rows on 64 bytes, as av_frame_get_buffer would lay them out. */
        int pitch = FFALIGN(f->width, 64);
        size_t luma = (size_t)pitch * f->height;
        av_frame_unref(d->nv12);
        if (!d->pool || d->pool_w != f->width || d->pool_h != f->height) {
            /* Buffers still out stay valid: an uninitialised pool is freed once the last of them comes back. */
            av_buffer_pool_uninit(&d->pool);
            d->pool = av_buffer_pool_init(luma + (size_t)pitch * ((f->height + 1) / 2) + AV_INPUT_BUFFER_PADDING_SIZE,
                                          NULL);
            d->pool_w = f->width;
            d->pool_h = f->height;
        }
        if (!d->pool || !(d->nv12->buf[0] = av_buffer_pool_get(d->pool))) {
            say(err, errlen, "NV12 frame: out of memory", 0);
            return AVERROR(ENOMEM);
        }
        d->nv12->format = AV_PIX_FMT_NV12;
        d->nv12->width = f->width;
        d->nv12->height = f->height;
        d->nv12->data[0] = d->nv12->buf[0]->data;
        d->nv12->data[1] = d->nv12->buf[0]->data + luma;
        d->nv12->linesize[0] = pitch;
        d->nv12->linesize[1] = pitch;
    }
    cw = (f->width + 1) / 2;
    ch = (f->height + 1) / 2;
    switch (f->format) {
    case AV_PIX_FMT_NV12:
        av_image_copy_plane(d->nv12->data[0], d->nv12->linesize[0], f->data[0], f->linesize[0], f->width, f->height);
        av_image_copy_plane(d->nv12->data[1], d->nv12->linesize[1], f->data[1], f->linesize[1], cw * 2, ch);
        return 0;
    case AV_PIX_FMT_YUV420P:
    case AV_PIX_FMT_YUVJ420P:
        av_image_copy_plane(d->nv12->data[0], d->nv12->linesize[0], f->data[0], f->linesize[0], f->width, f->height);
        for (y = 0; y < ch; y++) {
            const unsigned char *u = f->data[1] + (ptrdiff_t)y * f->linesize[1];
            const unsigned char *v = f->data[2] + (ptrdiff_t)y * f->linesize[2];
            unsigned char *uv = d->nv12->data[1] + (ptrdiff_t)y * d->nv12->linesize[1];
            for (x = 0; x < cw; x++) {
                uv[2 * x] = u[x];
                uv[2 * x + 1] = v[x];
            }
        }
        return 0;
    default:
        snprintf(err, errlen, "pictures in %s: only 8-bit 4:2:0 is shown", av_get_pix_fmt_name(f->format));
        return AVERROR(ENOSYS);
    }
}

/* The next picture: 1 and its texture, array slice, visible size and the frame to keep while it is drawn (freed
 * with luch_frame_free); 0 when there is none yet; negative with the reason in `err`. */
int luch_dec_receive(LuchDec *d, void **keep, ID3D11Texture2D **tex, unsigned *slice, int *w, int *h, char *err,
                     int errlen) {
    AVFrame *out;
    int r = avcodec_receive_frame(d->avctx, d->frame);
    if (r == AVERROR(EAGAIN) || r == AVERROR_EOF)
        return 0;
    if (r < 0) {
        say(err, errlen, "decode", r);
        return r;
    }
    d->got++;
    out = av_frame_alloc();
    if (!out) {
        av_frame_unref(d->frame);
        say(err, errlen, "out of memory", 0);
        return AVERROR(ENOMEM);
    }
    if (d->frame->format == AV_PIX_FMT_D3D11) {
        av_frame_move_ref(out, d->frame);
    } else if (!d->device) {
        /* Kept in memory: a reference to the NV12 copy (the next picture gets a buffer of its own while this one is
         * held). */
        r = to_nv12(d, d->frame, err, errlen);
        av_frame_unref(d->frame);
        if (r < 0) {
            av_frame_free(&out);
            return r;
        }
        if ((r = av_frame_ref(out, d->nv12)) < 0) {
            say(err, errlen, "NV12 frame", r);
            av_frame_free(&out);
            return r;
        }
        *tex = NULL;
        *slice = 0;
        *w = out->width;
        *h = out->height;
        *keep = out;
        return 1;
    } else {
        if ((r = to_nv12(d, d->frame, err, errlen)) < 0 ||
            (r = upload_pool(d, d->frame->width, d->frame->height, err, errlen)) < 0) {
            av_frame_unref(d->frame);
            av_frame_free(&out);
            return r;
        }
        av_frame_unref(d->frame);
        if ((r = av_hwframe_get_buffer(d->upload, out, 0)) < 0 ||
            (r = av_hwframe_transfer_data(out, d->nv12, 0)) < 0) {
            say(err, errlen, "upload", r);
            av_frame_free(&out);
            return r;
        }
    }
    *tex = (ID3D11Texture2D *)out->data[0];
    *slice = (unsigned)(intptr_t)out->data[1];
    *w = out->width;
    *h = out->height;
    *keep = out;
    return 1;
}

/* A picture kept in memory (a decoder opened without a device): its NV12 planes and their pitches. 0, or -1 for a
 * picture in a texture. */
int luch_frame_planes(void *keep, const unsigned char **y, int *ypitch, const unsigned char **uv, int *uvpitch) {
    const AVFrame *f = keep;
    if (f->format != AV_PIX_FMT_NV12 || !f->data[0] || !f->data[1])
        return -1;
    *y = f->data[0];
    *ypitch = f->linesize[0];
    *uv = f->data[1];
    *uvpitch = f->linesize[1];
    return 0;
}

void luch_frame_free(void *keep) {
    AVFrame *f = keep;
    av_frame_free(&f);
}

void luch_dec_close(LuchDec *d) {
    if (!d)
        return;
    avcodec_free_context(&d->avctx);
    av_frame_free(&d->frame);
    av_frame_free(&d->nv12);
    av_buffer_pool_uninit(&d->pool);
    av_packet_free(&d->pkt);
    av_buffer_unref(&d->upload);
    av_buffer_unref(&d->device);
    av_free(d);
}
