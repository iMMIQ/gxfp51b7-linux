// SPDX-License-Identifier: LGPL-3.0-or-later
// Deterministic synthetic sensor frames for offline libfprint TOD replay tests.
#include <math.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define WIDTH 80
#define HEIGHT 64
#define PIXELS (WIDTH * HEIGHT)

static void fill_background(uint16_t *out) {
  for (int y = 0; y < HEIGHT; y++) {
    for (int x = 0; x < WIDTH; x++) {
      out[y * WIDTH + x] = (uint16_t)(3200 + ((x * 3 + y * 5) % 23));
    }
  }
}

// Synthesizes a realistic 12-bit 80x64 ridge pattern with distinct frequency,
// orientation, and topology per finger_id, plus small pressure/gain variation.
static void fill_finger(uint16_t *out, int finger_id, int sample) {
  double cx = finger_id == 1 ? 36.0 : finger_id == 2 ? 44.0 : 28.0;
  double cy = finger_id == 1 ? 30.0 : finger_id == 2 ? 34.0 : 24.0;
  double freq = finger_id == 1 ? 0.72 : finger_id == 2 ? 0.88 : 1.06;
  double angle = finger_id == 1 ? 0.35 : finger_id == 2 ? -0.95 : 1.45;
  double ca = cos(angle), sa = sin(angle);
  double amp = 520.0 + (double)((sample % 3) - 1) * 28.0;
  double base = 1700.0 + (double)(((sample / 3) % 3) - 1) * 32.0;

  for (int y = 0; y < HEIGHT; y++) {
    for (int x = 0; x < WIDTH; x++) {
      double dx = (double)x - cx;
      double dy = (double)y - cy;
      double r = sqrt(dx * dx + dy * dy);
      double xr = dx * ca - dy * sa;
      double yr = dx * sa + dy * ca;
      double phase =
          (finger_id == 3)
              ? (xr * freq - 2.6 * cos(yr * 0.16) - 0.32 * r)
              : (xr * freq + (finger_id == 2 ? 2.2 : 1.8) * sin(yr * 0.09) +
                 (finger_id == 2 ? 0.24 : 0.18) * r);
      double warp =
          (finger_id == 3)
              ? cos((xr - yr) * 0.27) * sin((xr + yr) * 0.19)
              : sin((xr + (double)finger_id * 11.0) * 0.21) * cos(yr * 0.17);
      double val = base + sin(phase + 1.4 * warp) * amp;
      if (val < 100.0)
        val = 100.0;
      if (val > 4000.0)
        val = 4000.0;
      out[y * WIDTH + x] = (uint16_t)val;
    }
  }
}

static int current_finger(void) {
  const char *v = getenv("GXFP_MOCK_FINGER");
  return v ? atoi(v) : 1;
}

static atomic_int sample_counter = 0;

int __wrap_gxfp_prepare(const char *user, uint16_t *bg_out) {
  if (!user || !*user)
    return -1;
  if (bg_out)
    fill_background(bg_out);
  return 0;
}

int __wrap_gxfp_acquire(const uint16_t *bg, int mode, uint32_t timeout_secs,
                        const atomic_bool *cancel, uint16_t *out) {
  (void)bg;
  (void)timeout_secs;
  if (cancel && atomic_load(cancel))
    return -2;
  if (mode <= 0) {
    if (out)
      fill_background(out);
    return 0;
  }
  int f = current_finger();
  if (f <= 0)
    return -3;
  int s = atomic_fetch_add(&sample_counter, 1);
  if (out)
    fill_finger(out, f, s);
  return 0;
}
