/* SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 */
/* SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> */

/* Decodes an IVF file through the splot C API and writes the visible samples
 * of every picture to a raw file: Y, U, V rows, 8-bit samples as bytes,
 * 10-bit samples as little-endian uint16_t.
 *
 * Usage: decode <input.ivf> <output.raw> */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "splot.h"

static int write_picture(FILE *out, const SplotPicture *picture) {
    size_t bytes = picture->bit_depth > 8 ? 2 : 1;
    for (int i = 0; i < 3; i++) {
        const SplotPlane *plane = &picture->planes[i];
        if (!plane->data)
            continue;
        const unsigned char *base = (const unsigned char *)plane->data;
        for (uint32_t y = 0; y < plane->height; y++)
            if (fwrite(base + (ptrdiff_t)y * plane->stride, bytes, plane->width, out) != plane->width)
                return -1;
    }
    return 0;
}

static int drain_pictures(SplotDecoder *decoder, FILE *out, int *pictures, const char **io_error) {
    for (;;) {
        SplotPicture picture = {0};
        int result = splot_get_picture(decoder, &picture);
        if (result == SPLOT_EAGAIN || result == SPLOT_EOF)
            return SPLOT_OK;
        if (result != SPLOT_OK)
            return result;
        int written = write_picture(out, &picture);
        splot_picture_unref(&picture);
        if (written != 0) {
            *io_error = "output write failed";
            return SPLOT_OK;
        }
        (*pictures)++;
    }
}

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: %s <input.ivf> <output.raw>\n", argv[0]);
        return 2;
    }
    FILE *in = fopen(argv[1], "rb");
    FILE *out = in ? fopen(argv[2], "wb") : NULL;
    SplotDecoder *decoder = NULL;
    int result = SPLOT_OK;
    const char *io_error = NULL;
    int pictures = 0;

    if (!in || !out) {
        io_error = "cannot open the input or output file";
        goto cleanup;
    }
    unsigned char header[32];
    if (fread(header, 1, sizeof header, in) != sizeof header || memcmp(header, "DKIF", 4)) {
        io_error = "not an IVF file";
        goto cleanup;
    }
    unsigned int header_len = (unsigned int)header[6] | ((unsigned int)header[7] << 8);
    if (header_len < sizeof header) {
        io_error = "invalid IVF header";
        goto cleanup;
    }
    for (unsigned int i = sizeof header; i < header_len; i++) {
        if (fgetc(in) == EOF) {
            io_error = ferror(in) ? "input read failed" : "invalid IVF header";
            goto cleanup;
        }
    }

    SplotSettings settings;
    splot_default_settings(&settings);
    result = splot_open(&decoder, &settings);

    unsigned char record[12];
    while (result == SPLOT_OK && !io_error) {
        size_t read = fread(record, 1, sizeof record, in);
        if (read != sizeof record) {
            if (ferror(in))
                io_error = "input read failed";
            else if (read != 0)
                io_error = "truncated IVF record header";
            break;
        }
        size_t size = (size_t)record[0] | ((size_t)record[1] << 8) |
                      ((size_t)record[2] << 16) | ((size_t)record[3] << 24);
        unsigned char *data = malloc(size ? size : 1);
        if (!data) {
            io_error = "out of memory";
            break;
        }
        if (size > 0 && fread(data, 1, size, in) != size) {
            free(data);
            io_error = ferror(in) ? "input read failed" : "truncated IVF frame";
            break;
        }
        SplotDataProps props = {0};
        memcpy(&props.pts, record + 4, sizeof props.pts);
        for (;;) {
            result = splot_send_data(decoder, data, size, &props);
            if (result != SPLOT_EAGAIN)
                break;
            result = drain_pictures(decoder, out, &pictures, &io_error);
            if (result != SPLOT_OK || io_error)
                break;
        }
        free(data);
        if (result == SPLOT_OK && !io_error)
            result = drain_pictures(decoder, out, &pictures, &io_error);
    }
    if (result == SPLOT_OK && !io_error) {
        splot_drain(decoder);
        result = drain_pictures(decoder, out, &pictures, &io_error);
    }

cleanup:
    if (in && fclose(in) != 0 && !io_error)
        io_error = "input close failed";
    if (out && fclose(out) != 0 && !io_error)
        io_error = "output write failed";
    if (result != SPLOT_OK) {
        const char *detail = decoder ? splot_decoder_error(decoder) : NULL;
        if (detail)
            fprintf(stderr, "decode failed: %s (%d): %s\n", splot_strerror(result), result, detail);
        else
            fprintf(stderr, "decode failed: %s (%d)\n", splot_strerror(result), result);
        splot_close(&decoder);
        return 1;
    }
    splot_close(&decoder);
    if (io_error) {
        fprintf(stderr, "%s\n", io_error);
        return 1;
    }
    fprintf(stderr, "splot %s: %d picture(s)\n", splot_version(), pictures);
    return 0;
}
