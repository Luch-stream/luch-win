// Converting a file for a TV that cannot play it as it is (conv.c). SPDX-License-Identifier: GPL-3.0-or-later
#ifndef LUCH_CONV_H
#define LUCH_CONV_H
#include <stddef.h>
#include <stdint.h>

#define LUCH_MAX_TRACKS 16
// Seconds every output time is moved on by (conv.c, luch_conv_piece).
#define LUCH_CONV_SHIFT 10.0

typedef struct {
    char codec[48];  // Media3's MIME type: audio/ac3, audio/vnd.dts...
    int ch;
    int index;       // the stream's index in the file
    char lang[8];    // its language tag as the file gives it (ISO 639-2 or BCP 47); empty when none
    char title[128]; // its title (cut at a whole character); empty when none
} LuchTrack;

typedef struct {
    char container[48];
    double dur;
    int vindex;      // -1: no picture
    char vcodec[48];
    char vprofile[16];
    int bits, w, h;
    double fps;
    char hdr[8];
    int na;
    LuchTrack a[LUCH_MAX_TRACKS];
} LuchProbe;

typedef struct {
    char venc[32];     // the picture's encoder (h264_vaapi, hevc_videotoolbox, libx264...); empty copies it
    char device[64];   // VA-API's render node
    int w, h, bits, kbps;
    double fps;
    char aenc[16];     // the sound's encoder (aac, ac3); empty copies it
    int ch, akbps;
    int audio;         // the sound's stream index; -1 none
    double seg;        // a re-encoded picture's pieces, seconds
    double tol;        // a copied keyframe this far before a boundary starts the next piece
    int novideo;       // 1: the sound alone (an HLS audio rendition)
} LuchConvCfg;

// The sender's reader of a file it fetches itself: a path "luchio:<what>" is opened with open(what) (NULL: it
// cannot), read (bytes read, 0 at the end, -1 an error), sought (whence SEEK_SET, SEEK_CUR, SEEK_END or
// AVSEEK_SIZE 0x10000 for its size; -1 when it cannot) and closed. Its calls come from the converters' threads.
typedef struct {
    void *(*open)(const char *what);
    int (*read)(void *h, uint8_t *buf, int n);
    int64_t (*seek)(void *h, int64_t off, int whence);
    void (*close)(void *h);
} LuchReader;
void luch_conv_set_reader(const LuchReader *r);

typedef struct LuchConv LuchConv;

int luch_conv_probe(const char *path, LuchProbe *out, char *err, size_t en);
int luch_conv_keys(const char *path, double *out, int max, char *err, size_t en);
LuchConv *luch_conv_open(const char *path, const LuchConvCfg *cfg, char *err, size_t en);
// The init piece (ftyp, moov), known once a first piece was made; empty before.
int luch_conv_init(LuchConv *c, const uint8_t **data, size_t *len);
int luch_conv_seek(LuchConv *c, double start, char *err, size_t en);
// The piece from where the last one ended (or the seek) to `end`: 0, or 1 when nothing follows it.
int luch_conv_piece(LuchConv *c, double end, const uint8_t **data, size_t *len, char *err, size_t en);
void luch_conv_close(LuchConv *c);
// Threads each decoder and software encoder takes from now on; 0 (the default): as many as suit the machine.
void luch_conv_threads(int n);
int luch_conv_has_encoder(const char *name);
// Whether the encoder `name` opens here for `bits` (8 or 10), on the VA-API node `device` for a VA-API one.
int luch_conv_encoder_opens(const char *name, const char *device, int bits);
// For a test: the tone map of one 16-bit BT.2020 RGB pixel (`trc` 16: PQ, 18: HLG) to 16-bit BT.709 SDR, in place.
void luch_conv_tonemap_px(int trc, double peak_nits, uint16_t px[3]);
#endif
