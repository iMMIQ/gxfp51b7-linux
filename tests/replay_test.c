// SPDX-License-Identifier: LGPL-3.0-or-later
// Offline end-to-end libfprint TOD replay test:
// exercises probe, open, enroll, verify (+/-), identify (1:N +/-),
// suspend/resume.
#include <gio/gio.h>
#include <glib/gstdio.h>
#include <libfprint-2/fprint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void on_enroll_progress(FpDevice *dev, gint completed, FpPrint *print,
                               gpointer user_data, GError *error) {
  (void)dev;
  (void)print;
  int *stages = user_data;
  if (!error)
    *stages = completed;
}

static FpPrint *enroll_finger(FpDevice *dev, const char *finger_env,
                              FpFinger finger) {
  g_setenv("GXFP_MOCK_FINGER", finger_env, TRUE);
  FpPrint *tmpl = fp_print_new(dev);
  fp_print_set_username(tmpl, "testuser");
  fp_print_set_finger(tmpl, finger);
  int stages = 0;
  GError *err = NULL;
  FpPrint *enrolled =
      fp_device_enroll_sync(dev, tmpl, NULL, on_enroll_progress, &stages, &err);
  if (err || !enrolled) {
    fprintf(stderr, "FAIL: enroll(%s) failed: %s\n", finger_env,
            err ? err->message : "null print");
    g_clear_error(&err);
    return NULL;
  }
  if (stages != 12) {
    fprintf(stderr, "FAIL: expected 12 enroll stages, got %d\n", stages);
    g_object_unref(enrolled);
    return NULL;
  }
  return enrolled;
}

int main(void) {
  g_setenv("FP_GXFP51B7_DEVICE", "mock", TRUE);
  gchar *study_dir = g_dir_make_tmp("gxfp-study-XXXXXX", NULL);
  if (!study_dir) {
    fprintf(stderr, "FAIL: could not create temp study dir\n");
    return 1;
  }
  g_setenv("GXFP_MOCK_STUDY_DIR", study_dir, TRUE);

  g_autoptr(FpContext) ctx = fp_context_new();
  GPtrArray *devs = fp_context_get_devices(ctx);
  FpDevice *dev = NULL;
  for (guint i = 0; i < devs->len; i++) {
    FpDevice *d = g_ptr_array_index(devs, i);
    if (g_strcmp0(fp_device_get_driver(d), "gxfp51b7") == 0) {
      dev = d;
      break;
    }
  }
  if (!dev) {
    fprintf(stderr, "FAIL: gxfp51b7 TOD driver not discovered via FpContext\n");
    return 1;
  }
  if (!fp_device_has_feature(dev, FP_DEVICE_FEATURE_VERIFY) ||
      !fp_device_has_feature(dev, FP_DEVICE_FEATURE_IDENTIFY)) {
    fprintf(stderr, "FAIL: missing VERIFY or IDENTIFY feature flags\n");
    return 1;
  }
  if (fp_device_get_nr_enroll_stages(dev) != 12) {
    fprintf(stderr, "FAIL: unexpected nr_enroll_stages=%d\n",
            fp_device_get_nr_enroll_stages(dev));
    return 1;
  }

  GError *err = NULL;
  if (!fp_device_open_sync(dev, NULL, &err)) {
    fprintf(stderr, "FAIL: open failed: %s\n", err->message);
    return 1;
  }

  g_autoptr(FpPrint) p1 = enroll_finger(dev, "1", FP_FINGER_RIGHT_INDEX);
  g_autoptr(FpPrint) p2 = enroll_finger(dev, "2", FP_FINGER_LEFT_INDEX);
  if (!p1 || !p2)
    return 1;

  // 1:1 verify positive
  g_setenv("GXFP_MOCK_FINGER", "1", TRUE);
  gboolean match = FALSE;
  if (!fp_device_verify_sync(dev, p1, NULL, NULL, NULL, &match, NULL, &err) ||
      !match) {
    fprintf(stderr, "FAIL: positive verify failed (match=%d err=%s)\n", match,
            err ? err->message : "none");
    return 1;
  }

  // 1:1 verify negative
  g_setenv("GXFP_MOCK_FINGER", "2", TRUE);
  match = TRUE;
  if (!fp_device_verify_sync(dev, p1, NULL, NULL, NULL, &match, NULL, &err) ||
      match) {
    fprintf(stderr, "FAIL: negative verify unexpectedly matched\n");
    return 1;
  }

  // 1:N identify positive (matches second print in gallery)
  g_autoptr(GPtrArray) gallery = g_ptr_array_new();
  g_ptr_array_add(gallery, p1);
  g_ptr_array_add(gallery, p2);
  g_setenv("GXFP_MOCK_FINGER", "2", TRUE);
  FpPrint *matched = NULL;
  if (!fp_device_identify_sync(dev, gallery, NULL, NULL, NULL, &matched, NULL,
                               &err) ||
      matched != p2) {
    fprintf(stderr, "FAIL: identify(finger 2) expected p2, got %p (err=%s)\n",
            (void *)matched, err ? err->message : "none");
    return 1;
  }

  // 1:N identify negative (unknown finger 3)
  g_setenv("GXFP_MOCK_FINGER", "3", TRUE);
  matched = p1;
  if (!fp_device_identify_sync(dev, gallery, NULL, NULL, NULL, &matched, NULL,
                               &err) ||
      matched != NULL) {
    fprintf(stderr, "FAIL: identify(finger 3) expected NULL, got %p\n",
            (void *)matched);
    return 1;
  }

  // Run a few extra positive verifications to exercise templateStudy
  // persistence and studied-gallery reload across calls.
  g_setenv("GXFP_MOCK_FINGER", "1", TRUE);
  for (int i = 0; i < 3; i++) {
    match = FALSE;
    if (!fp_device_verify_sync(dev, p1, NULL, NULL, NULL, &match, NULL, &err) ||
        !match) {
      fprintf(stderr, "FAIL: repeated verify %d failed (match=%d err=%s)\n", i,
              match, err ? err->message : "none");
      return 1;
    }
  }

  // Suspend / resume lifecycle check
  if (!fp_device_suspend_sync(dev, NULL, &err)) {
    fprintf(stderr, "FAIL: suspend failed: %s\n", err->message);
    return 1;
  }
  if (!fp_device_resume_sync(dev, NULL, &err)) {
    fprintf(stderr, "FAIL: resume failed: %s\n", err->message);
    return 1;
  }

  if (!fp_device_close_sync(dev, NULL, &err)) {
    fprintf(stderr, "FAIL: close failed: %s\n", err->message);
    return 1;
  }

  // Verify studied sidecar directory persisted adaptive templateStudy updates.
  GDir *sd = g_dir_open(study_dir, 0, NULL);
  int studied_files = 0;
  if (sd) {
    const gchar *name;
    while ((name = g_dir_read_name(sd)) != NULL) {
      studied_files++;
      gchar *fp = g_build_filename(study_dir, name, NULL);
      g_unlink(fp);
      g_free(fp);
    }
    g_dir_close(sd);
  }
  g_rmdir(study_dir);
  g_free(study_dir);
  if (studied_files < 1) {
    fprintf(stderr, "FAIL: expected at least 1 templateStudy sidecar file\n");
    return 1;
  }

  printf("PASS: offline libfprint TOD replay test (probe, enroll x2, verify "
         "+/-, identify 1:N +/-, templateStudy files=%d, suspend/resume)\n",
         studied_files);
  return 0;
}
