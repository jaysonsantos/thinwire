// Draws one emoji with Pango and Cairo, which know each format of colour fonts.
#include <pango/pangocairo.h>
#include <stdint.h>
#include <string.h>

// Fills 'out' with px * px straight RGBA pixels. Answers 1, or 0 when nothing shows.
int32_t thinwire_emoji_draw(const uint8_t *text, uint64_t len, uint32_t px, uint8_t *out, uint64_t cap) {
    if (px == 0 || px > 512 || len == 0 || len > 256 || cap < (uint64_t)px * px * 4) return 0;
    cairo_surface_t *surface = cairo_image_surface_create(CAIRO_FORMAT_ARGB32, (int)px, (int)px);
    cairo_t *cr = cairo_create(surface);
    PangoLayout *layout = pango_cairo_create_layout(cr);
    PangoFontDescription *font = pango_font_description_from_string("emoji");
    pango_font_description_set_absolute_size(font, px * 0.8 * PANGO_SCALE);
    pango_layout_set_font_description(layout, font);
    pango_layout_set_text(layout, (const char *)text, (int)len);
    PangoRectangle ink;
    pango_layout_get_extents(layout, &ink, NULL);
    int32_t drawn = 0;
    if (ink.width > 0 && ink.height > 0) {
        double w = (double)ink.width / PANGO_SCALE, h = (double)ink.height / PANGO_SCALE;
        double k = px / (w > h ? w : h);
        cairo_translate(cr, (px - w * k) / 2, (px - h * k) / 2);
        cairo_scale(cr, k, k);
        cairo_move_to(cr, -(double)ink.x / PANGO_SCALE, -(double)ink.y / PANGO_SCALE);
        cairo_set_source_rgb(cr, 0.5, 0.5, 0.5);
        pango_cairo_show_layout(cr, layout);
        cairo_surface_flush(surface);
        const uint8_t *data = cairo_image_surface_get_data(surface);
        int stride = cairo_image_surface_get_stride(surface);
        for (uint32_t y = 0; data && y < px; y++) {
            for (uint32_t x = 0; x < px; x++) {
                uint32_t p;
                memcpy(&p, data + (size_t)y * (size_t)stride + x * 4u, 4);
                uint32_t a = p >> 24;
                uint8_t *q = out + ((size_t)y * px + x) * 4;
                for (int c = 0; c < 3; c++) {
                    uint32_t v = (p >> (16 - 8 * c)) & 0xFFu;
                    q[c] = a == 0 ? 0 : (uint8_t)(v >= a ? 255 : (v * 255 + a / 2) / a);
                }
                q[3] = (uint8_t)a;
                if (a != 0) drawn = 1;
            }
        }
    }
    pango_font_description_free(font);
    g_object_unref(layout);
    cairo_destroy(cr);
    cairo_surface_destroy(surface);
    return drawn;
}
