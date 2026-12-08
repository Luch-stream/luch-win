/* ffdec.c's processor path without a device (run.sh): an H.264 Annex B file decoded with each picture held until
 * the next is out, as the presenter does. Fails when a held picture changes or shares its buffer with the next;
 * prints the time luch_dec_receive takes per picture. */
#include "../../src/win/ffdec.c"
#include <libavcodec/avcodec.h>
#include <stdlib.h>
#include <time.h>

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
static unsigned long long sum(void *keep) {
    const unsigned char *y, *uv; int yp, uvp; const AVFrame *f = keep;
    unsigned long long s = 1469598103934665603ULL;
    luch_frame_planes(keep, &y, &yp, &uv, &uvp);
    for (int r = 0; r < f->height; r += 7) for (int c = 0; c < f->width; c += 13) s = (s ^ y[r * yp + c]) * 1099511628211ULL;
    for (int r = 0; r < f->height / 2; r += 5) for (int c = 0; c < f->width; c += 11) s = (s ^ uv[r * uvp + c]) * 1099511628211ULL;
    return s;
}
int main(int argc, char **argv) {
    char err[256];
    if (argc < 2) { fprintf(stderr, "usage: %s CLIP.h264\n", argv[0]); return 2; }
    FILE *fp = fopen(argv[1], "rb");
    if (!fp) { perror(argv[1]); return 2; }
    fseek(fp, 0, SEEK_END); long n = ftell(fp); fseek(fp, 0, SEEK_SET);
    unsigned char *buf = malloc(n); fread(buf, 1, n, fp); fclose(fp);
    LuchDec *d = luch_dec_open(LUCH_H264, 0, NULL, err, sizeof err);
    if (!d) { fprintf(stderr, "open: %s\n", err); return 1; }
    AVCodecParserContext *p = av_parser_init(AV_CODEC_ID_H264);
    AVCodecContext *pc = avcodec_alloc_context3(NULL);
    void *held = NULL; unsigned long long heldsum = 0; const unsigned char *heldy = NULL;
    double t = 0; int pics = 0, bad = 0, same = 0;
    unsigned char *at = buf; long left = n;
    while (left > 0 || 1) {
        unsigned char *au; int aulen;
        int used = av_parser_parse2(p, pc, &au, &aulen, at, (int)left, AV_NOPTS_VALUE, AV_NOPTS_VALUE, 0);
        at += used; left -= used;
        if (aulen) {
            if (luch_dec_send(d, au, aulen, p->key_frame == 1, err, sizeof err) < 0) { fprintf(stderr, "send: %s\n", err); }
            for (;;) {
                void *keep; ID3D11Texture2D *tex; unsigned slice; int w, h;
                double t0 = now();
                int r = luch_dec_receive(d, &keep, &tex, &slice, &w, &h, err, sizeof err);
                t += now() - t0;
                if (r <= 0) break;
                pics++;
                const unsigned char *y, *uv; int yp, uvp;
                luch_frame_planes(keep, &y, &yp, &uv, &uvp);
                if (held) {
                    if (sum(held) != heldsum) bad++;
                    if (y == heldy) same++;
                    luch_frame_free(held);
                }
                held = keep; heldsum = sum(keep); heldy = y;
            }
        }
        if (left <= 0 && !aulen) break;
    }
    if (held) luch_frame_free(held);
    luch_dec_close(d);
    if (!pics) { fprintf(stderr, "no picture decoded\n"); return 1; }
    printf("%d pictures, receive %.1f us/picture, held pictures changed: %d, shared buffers: %d\n", pics, t / pics * 1e6, bad, same);
    return bad || same;
}
