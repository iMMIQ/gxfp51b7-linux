// SPDX-License-Identifier: LGPL-3.0-or-later
// libfprint TOD adapter directly linking ChicagoHS and Rust libgxfp capture.
#include "goodix-chicago-runtime.h"
#include <drivers_api.h>
#include <gio/gio.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

#define PIXELS 5120u
#define MAX_PART (2u * 1024u * 1024u)
_Static_assert(sizeof(atomic_bool) == 1, "atomic_bool ABI mismatch");

extern int gxfp_prepare(const char *user, uint16_t *bg_out);
extern int gxfp_acquire(const uint16_t *bg, int mode, uint32_t timeout_secs,
                        const atomic_bool *cancel, uint16_t *out);
extern size_t gxfp_print_encode(const uint16_t *bg, const uint8_t *cal,
                                size_t cal_len, const uint8_t *gal,
                                size_t gal_len, uint8_t *out, size_t cap);
extern int gxfp_print_decode(const uint8_t *data, size_t len, uint16_t *bg_out,
                             uint8_t *cal_out, size_t *cal_len,
                             uint8_t *gal_out, size_t *gal_len);

typedef struct {
  FpDevice parent;
  guint serial, completed, timer;
  atomic_bool cancelled;
} FpiDeviceGxfp51b7;
typedef FpDeviceClass FpiDeviceGxfp51b7Class;
G_DEFINE_TYPE(FpiDeviceGxfp51b7, fpi_device_gxfp51b7, FP_TYPE_DEVICE)

typedef struct {
  gboolean enroll;
  gchar *user;
  GVariant *input;
} Request;
typedef struct {
  GVariant *print;
  gboolean match;
} Result;
typedef enum { EV_WAIT, EV_CAPTURED, EV_LIFT, EV_PROGRESS, EV_RETRY } EvKind;
typedef struct {
  FpiDeviceGxfp51b7 *self;
  guint serial, num;
  EvKind kind;
} Event;

static void result_free(Result *r) {
  if (r) {
    g_clear_pointer(&r->print, g_variant_unref);
    g_free(r);
  }
}
static void request_free(Request *r) {
  g_free(r->user);
  g_clear_pointer(&r->input, g_variant_unref);
  g_free(r);
}

static gboolean event_on_main(gpointer data) {
  Event *e = data;
  FpDevice *dev = FP_DEVICE(e->self);
  FpiDeviceAction act = fpi_device_get_current_action(dev);
  static const gchar *const msgs[] = {
      "Cover the sensor fully and try again", "Move the finger lower",
      "Move the finger higher", "Move the finger right",
      "Move the finger left"};
  if (e->serial == e->self->serial &&
      (act == FPI_DEVICE_ACTION_ENROLL || act == FPI_DEVICE_ACTION_VERIFY)) {
    if (e->kind == EV_WAIT)
      fpi_device_report_finger_status(dev, FP_FINGER_STATUS_NEEDED);
    else if (e->kind == EV_CAPTURED)
      fpi_device_report_finger_status(dev, FP_FINGER_STATUS_PRESENT);
    else if (e->kind == EV_LIFT) {
      fpi_device_report_finger_status(dev, FP_FINGER_STATUS_PRESENT);
      if (act == FPI_DEVICE_ACTION_ENROLL)
        fpi_device_enroll_progress(
            dev, (gint)e->self->completed, NULL,
            fpi_device_retry_new_msg(FP_DEVICE_RETRY_REMOVE_FINGER,
                                     "Lift the finger completely"));
    } else if (e->kind == EV_PROGRESS && act == FPI_DEVICE_ACTION_ENROLL) {
      e->self->completed = e->num;
      fpi_device_enroll_progress(dev, (gint)e->num, NULL, NULL);
    } else if (e->kind == EV_RETRY) {
      GError *err = fpi_device_retry_new_msg(
          e->num ? FP_DEVICE_RETRY_CENTER_FINGER : FP_DEVICE_RETRY_GENERAL,
          "%s", e->num < G_N_ELEMENTS(msgs) ? msgs[e->num] : msgs[0]);
      if (act == FPI_DEVICE_ACTION_ENROLL)
        fpi_device_enroll_progress(dev, (gint)e->self->completed, NULL, err);
      else
        fpi_device_verify_report(dev, FPI_MATCH_ERROR, NULL, err);
    }
  }
  g_object_unref(e->self);
  g_free(e);
  return G_SOURCE_REMOVE;
}

static void report(FpiDeviceGxfp51b7 *self, EvKind kind, guint num) {
  Event *e = g_new0(Event, 1);
  *e = (Event){g_object_ref(self), self->serial, num, kind};
  g_main_context_invoke(NULL, event_on_main, e);
}

static gboolean acquire(FpiDeviceGxfp51b7 *self, const uint16_t *bg, int mode,
                        guint secs, uint16_t *out, GError **error) {
  if (mode == 0)
    report(self, EV_LIFT, 0);
  else if (mode > 0)
    report(self, EV_WAIT, 0);
  int rc = gxfp_acquire(bg, mode, secs, &self->cancelled, out);
  if (rc == 0) {
    if (mode > 0)
      report(self, EV_CAPTURED, 0);
    return TRUE;
  }
  g_set_error_literal(error, G_IO_ERROR,
                      rc == -2   ? G_IO_ERROR_CANCELLED
                      : rc == -3 ? G_IO_ERROR_TIMED_OUT
                                 : G_IO_ERROR_FAILED,
                      rc == -2   ? "Cancelled"
                      : rc == -3 ? "Capture deadline reached"
                                 : "Sensor capture failed");
  return FALSE;
}

static gboolean insert_sub(GoodixChicagoEnrollment *gal,
                           const GoodixChicagoSubtemplateView *v,
                           GoodixChicagoEnrollmentResult *er, GError **error) {
  return goodix_chicago_enrollment_get_count(gal) == 0
             ? goodix_chicago_enrollment_insert_first(
                   gal, v->records, v->record_count, v->active_count,
                   v->quality, v->coverage, v->metric_data, er, error)
             : goodix_chicago_enrollment_insert_next(
                   gal, v->records, v->record_count, v->active_count,
                   v->quality, v->coverage, v->metric_data, er, error);
}

static void task_run(GTask *task, gpointer object, gpointer data,
                     GCancellable *cancel) {
  (void)cancel;
  FpiDeviceGxfp51b7 *self = object;
  Request *req = data;
  GError *error = NULL;
  Result *res = g_new0(Result, 1);
  uint16_t bg[PIXELS], refreshed[PIXELS], raw[PIXELS];
  GBytes *cal = NULL;
  GoodixChicagoPreprocessor *pre = NULL;
  GoodixChicagoEnrollment *gal = NULL;
  GoodixChicagoRuntimeProbe *deferred = NULL;

  if (gxfp_prepare(req->user, req->enroll ? bg : NULL) != 0) {
    g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_PERMISSION_DENIED,
                        "Account or configuration validation failed");
    goto fail;
  }

  if (req->enroll) {
    if (!acquire(self, bg, 0, 20, NULL, &error) ||
        !acquire(self, bg, -1, 15, refreshed, &error))
      goto fail;
    cal = goodix_chicago_calibration_generate(refreshed);
    pre = goodix_chicago_preprocessor_new(cal, refreshed, &error);
    gal = goodix_chicago_enrollment_new();
    if (!pre || !gal)
      goto fail;
    GoodixChicagoEngineEnrollmentPolicy policy;
    goodix_chicago_engine_enrollment_policy_init(&policy);
    gint64 overall = g_get_monotonic_time() + 600 * G_TIME_SPAN_SECOND;

    for (int i = 0; i < 50; i++) {
      if (g_get_monotonic_time() >= overall) {
        g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_TIMED_OUT,
                            "Enrollment deadline reached");
        goto fail;
      }
      if (!acquire(self, refreshed, 1, 30, raw, &error))
        goto fail;
      GoodixChicagoRuntimeReject reject = GOODIX_CHICAGO_RUNTIME_REJECT_NONE;
      g_autoptr(GoodixChicagoRuntimeProbe) probe =
          goodix_chicago_runtime_prepare_probe(pre, raw, &reject, &error);
      if (!probe) {
        if (error)
          goto fail;
        report(self, EV_RETRY, 0);
      } else {
        if (goodix_chicago_enrollment_get_count(gal) >=
            GOODIX_CHICAGO_ENROLLMENT_CAPACITY) {
          g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_NO_SPACE,
                              "Enrollment capacity reached");
          goto fail;
        }
        GoodixChicagoEnrollmentResult er;
        if (!insert_sub(gal, goodix_chicago_runtime_probe_get_view(probe), &er,
                        &error))
          goto fail;
        guint pos_reject = 0;
        gboolean acc = goodix_chicago_engine_enrollment_policy_accept(
            &policy, er.position_x, er.position_y, &pos_reject);
        if (policy.defer_current_sample) {
          if (deferred || !goodix_chicago_enrollment_drop_last(gal, &error))
            goto fail;
          deferred = g_steal_pointer(&probe);
        }
        if (policy.restore_deferred_sample) {
          if (!deferred ||
              !insert_sub(gal, goodix_chicago_runtime_probe_get_view(deferred),
                          &er, &error))
            goto fail;
          g_clear_pointer(&deferred, goodix_chicago_runtime_probe_free);
        }
        report(self, acc ? EV_PROGRESS : EV_RETRY,
               acc ? policy.used : pos_reject);
      }
      if (policy.used >= 12) {
        g_autoptr(GBytes) gb = goodix_chicago_enrollment_pack(gal, &error);
        if (!gb)
          goto fail;
        gsize cl = 0, gl = 0;
        uint8_t *buf = g_malloc(MAX_PART);
        size_t n =
            gxfp_print_encode(refreshed, g_bytes_get_data(cal, &cl), cl,
                              g_bytes_get_data(gb, &gl), gl, buf, MAX_PART);
        if (!n) {
          g_free(buf);
          g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_FAILED,
                              "Print serialization failed");
          goto fail;
        }
        res->print = g_variant_ref_sink(
            g_variant_new_fixed_array(G_VARIANT_TYPE_BYTE, buf, n, 1));
        g_free(buf);
        goto done;
      }
      if (!acquire(self, refreshed, 0, 20, NULL, &error))
        goto fail;
    }
    g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_FAILED,
                        "Enrollment attempt limit reached");
    goto fail;
  } else {
    gsize in_len = 0;
    const uint8_t *in_p = g_variant_get_fixed_array(req->input, &in_len, 1);
    uint8_t *cal_b = g_malloc(MAX_PART), *gal_b = g_malloc(MAX_PART);
    size_t cal_len = MAX_PART, gal_len = MAX_PART;
    int rc =
        gxfp_print_decode(in_p, in_len, bg, cal_b, &cal_len, gal_b, &gal_len);
    if (rc != 0) {
      g_free(cal_b);
      g_free(gal_b);
      g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_INVALID_DATA,
                          "Unsupported Chicago print");
      goto fail;
    }
    cal = g_bytes_new_take(g_realloc(cal_b, cal_len), cal_len);
    pre = goodix_chicago_preprocessor_new(cal, bg, &error);
    if (pre)
      gal = goodix_chicago_enrollment_unpack(gal_b, gal_len, &error);
    g_free(gal_b);
    if (!pre || !gal)
      goto fail;
    gint64 deadline = g_get_monotonic_time() + 12 * G_TIME_SPAN_SECOND;
    while (g_get_monotonic_time() < deadline) {
      guint left = (guint)MAX(1, (deadline - g_get_monotonic_time()) /
                                     G_TIME_SPAN_SECOND);
      if (!acquire(self, bg, 1, left, raw, &error))
        goto fail;
      GoodixChicagoRuntimeReject reject = GOODIX_CHICAGO_RUNTIME_REJECT_NONE;
      g_autoptr(GoodixChicagoRuntimeProbe) probe =
          goodix_chicago_runtime_prepare_probe(pre, raw, &reject, &error);
      if (!probe) {
        if (error)
          goto fail;
        report(self, EV_RETRY, 0);
        guint rem = (guint)MAX(1, (deadline - g_get_monotonic_time()) /
                                      G_TIME_SPAN_SECOND);
        if (!acquire(self, bg, 0, rem, NULL, &error))
          goto fail;
        continue;
      }
      GoodixChicagoMatchTemplateResult mr;
      goodix_chicago_match_template_type24(
          gal, goodix_chicago_runtime_probe_get_view(probe),
          GOODIX_CHICAGO_RUNTIME_SELECTOR_THRESHOLD, &mr);
      res->match = mr.score > 0;
      goto done;
    }
    g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_TIMED_OUT,
                        "Verification deadline reached");
    goto fail;
  }

done:
  g_clear_pointer(&deferred, goodix_chicago_runtime_probe_free);
  g_clear_pointer(&gal, goodix_chicago_enrollment_free);
  g_clear_pointer(&pre, goodix_chicago_preprocessor_free);
  g_clear_pointer(&cal, g_bytes_unref);
  g_task_return_pointer(task, res, (GDestroyNotify)result_free);
  return;
fail:
  g_clear_pointer(&deferred, goodix_chicago_runtime_probe_free);
  g_clear_pointer(&gal, goodix_chicago_enrollment_free);
  g_clear_pointer(&pre, goodix_chicago_preprocessor_free);
  g_clear_pointer(&cal, g_bytes_unref);
  result_free(res);
  g_task_return_error(task,
                      error ? error
                            : g_error_new_literal(G_IO_ERROR, G_IO_ERROR_FAILED,
                                                  "Operation failed"));
}

static gboolean deadline_cb(gpointer data) {
  FpiDeviceGxfp51b7 *self = data;
  self->timer = 0;
  atomic_store(&self->cancelled, 1);
  return G_SOURCE_REMOVE;
}

static void finished(GObject *object, GAsyncResult *async, gpointer unused) {
  (void)unused;
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)object;
  FpDevice *dev = FP_DEVICE(self);
  Request *req = g_task_get_task_data(G_TASK(async));
  GError *error = NULL;
  Result *res = g_task_propagate_pointer(G_TASK(async), &error);
  if (self->timer) {
    g_source_remove(self->timer);
    self->timer = 0;
  }
  self->serial++;
  fpi_device_report_finger_status(dev, FP_FINGER_STATUS_NONE);
  if (error) {
    fpi_device_action_error(dev, error);
    return;
  }
  if (req->enroll) {
    FpPrint *print = NULL;
    fpi_device_get_enroll_data(dev, &print);
    fpi_print_set_type(print, FPI_PRINT_RAW);
    fpi_print_set_device_stored(print, FALSE);
    g_object_set(print, "fpi-data", res->print, NULL);
    fpi_device_enroll_complete(dev, g_object_ref(print), NULL);
  } else {
    fpi_device_verify_report(
        dev, res->match ? FPI_MATCH_SUCCESS : FPI_MATCH_FAIL, NULL, NULL);
    fpi_device_verify_complete(dev, NULL);
  }
  result_free(res);
}

static void start(FpDevice *dev, gboolean enroll) {
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)dev;
  FpPrint *print = NULL;
  if (enroll)
    fpi_device_get_enroll_data(dev, &print);
  else
    fpi_device_get_verify_data(dev, &print);
  const gchar *user = print ? fp_print_get_username(print) : NULL;
  if (!user || !*user) {
    fpi_device_action_error(
        dev, fpi_device_error_new_msg(FP_DEVICE_ERROR_GENERAL,
                                      "An enrolled account is required"));
    return;
  }
  Request *req = g_new0(Request, 1);
  req->enroll = enroll;
  req->user = g_strdup(user);
  if (!enroll) {
    g_object_get(print, "fpi-data", &req->input, NULL);
    gsize len = 0;
    if (!req->input ||
        !g_variant_is_of_type(req->input, G_VARIANT_TYPE("ay")) ||
        !g_variant_get_fixed_array(req->input, &len, 1) || !len ||
        len > MAX_PART) {
      request_free(req);
      fpi_device_action_error(
          dev, fpi_device_error_new(FP_DEVICE_ERROR_DATA_INVALID));
      return;
    }
  }
  atomic_store(&self->cancelled, 0);
  self->serial++;
  self->completed = 0;
  self->timer = g_timeout_add_seconds(enroll ? 660 : 30, deadline_cb, self);
  GTask *task =
      g_task_new(self, fpi_device_get_cancellable(dev), finished, NULL);
  g_task_set_task_data(task, req, (GDestroyNotify)request_free);
  g_task_set_return_on_cancel(task, FALSE);
  g_task_run_in_thread(task, task_run);
  g_object_unref(task);
}

static void enroll(FpDevice *dev) { start(dev, TRUE); }
static void verify(FpDevice *dev) { start(dev, FALSE); }
static void cancel(FpDevice *dev) {
  atomic_store(&((FpiDeviceGxfp51b7 *)dev)->cancelled, 1);
}
static void probe(FpDevice *dev) {
  if (geteuid() != 0 ||
      g_strcmp0(fpi_device_get_virtual_env(dev), "/dev/goodix_bios_sealed") !=
          0 ||
      !g_file_test("/sys/bus/acpi/devices/GXFP51B7:00", G_FILE_TEST_IS_DIR)) {
    fpi_device_probe_complete(
        dev, NULL, NULL, fpi_device_error_new(FP_DEVICE_ERROR_NOT_SUPPORTED));
    return;
  }
  fpi_device_probe_complete(dev, "gxfp51b7-ec-chicagohs",
                            "GXFP51B7 fingerprint sensor", NULL);
}
static void open_dev(FpDevice *dev) { fpi_device_open_complete(dev, NULL); }
static void close_dev(FpDevice *dev) { fpi_device_close_complete(dev, NULL); }
static void fpi_device_gxfp51b7_init(FpiDeviceGxfp51b7 *self) { (void)self; }
static void fpi_device_gxfp51b7_class_init(FpiDeviceGxfp51b7Class *klass) {
  static const FpIdEntry ids[] = {{.virtual_envvar = "FP_GXFP51B7_DEVICE"},
                                  {.virtual_envvar = NULL}};
  klass->id = "gxfp51b7";
  klass->full_name = "GXFP51B7 EC ChicagoHS";
  klass->type = FP_DEVICE_TYPE_VIRTUAL;
  klass->id_table = ids;
  klass->nr_enroll_stages = 12;
  klass->scan_type = FP_SCAN_TYPE_PRESS;
  klass->temp_hot_seconds = -1;
  klass->probe = probe;
  klass->open = open_dev;
  klass->close = close_dev;
  klass->enroll = enroll;
  klass->verify = verify;
  klass->cancel = cancel;
  fpi_device_class_auto_initialize_features(klass);
}
GType fpi_tod_shared_driver_get_type(void) {
  return fpi_device_gxfp51b7_get_type();
}
