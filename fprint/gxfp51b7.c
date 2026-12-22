// SPDX-License-Identifier: LGPL-3.0-or-later
// libfprint TOD adapter directly linking ChicagoHS and Rust libgxfp capture.
#define FP_COMPONENT "gxfp51b7"

#include "goodix-chicago-runtime.h"
#include <drivers_api.h>
#include <fpi-log.h>
#include <gio/gio.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

#define PIXELS 5120u
#define MAX_PART (2u * 1024u * 1024u)
_Static_assert(sizeof(atomic_bool) == 1, "atomic_bool ABI mismatch");

typedef void (*GxfpLogFn)(int level, const char *msg);
extern void gxfp_set_logger(GxfpLogFn cb);
extern int gxfp_prepare(const char *user, uint16_t *bg_out);
extern int gxfp_acquire(const uint16_t *bg, int mode, uint32_t timeout_secs,
                        const atomic_bool *cancel, uint16_t *out);
extern size_t gxfp_print_encode(const uint16_t *bg, const uint8_t *cal,
                                size_t cal_len, const uint8_t *gal,
                                size_t gal_len, uint8_t *out, size_t cap);
extern int gxfp_print_decode(const uint8_t *data, size_t len, uint16_t *bg_out,
                             uint8_t *cal_out, size_t *cal_len,
                             uint8_t *gal_out, size_t *gal_len);
extern size_t gxfp_study_load(const uint8_t *base_data, size_t base_len,
                              uint8_t *out, size_t cap, const char *study_dir);
extern int gxfp_study_save(const uint8_t *base_data, size_t base_len,
                           const uint8_t *updated_data, size_t updated_len,
                           const char *study_dir);

static const char *get_study_dir(void) {
#ifdef GXFP_TEST_MOCK
  return g_getenv("GXFP_MOCK_STUDY_DIR");
#else
  return NULL;
#endif
}

typedef struct {
  FpDevice parent;
  guint serial, completed;
  GSource *timer;
  gboolean suspended;
  GTask *deferred_task;
  atomic_bool cancelled;
} FpiDeviceGxfp51b7;
typedef FpDeviceClass FpiDeviceGxfp51b7Class;
G_DEFINE_TYPE(FpiDeviceGxfp51b7, fpi_device_gxfp51b7, FP_TYPE_DEVICE)

typedef enum { ACT_ENROLL, ACT_VERIFY, ACT_IDENTIFY } ActionKind;

typedef struct {
  FpPrint *print;
  GVariant *data;
} PrintEntry;

typedef struct {
  ActionKind kind;
  gchar *user;
  GPtrArray *entries; /* PrintEntry* for verify/identify */
} Request;

typedef struct {
  GVariant *print;
  FpPrint *matched;
  gboolean match;
} Result;

typedef struct {
  FpPrint *print;
  GVariant *base_data;
  uint16_t bg[PIXELS];
  GBytes *cal;
  GoodixChicagoPreprocessor *pre;
  GoodixChicagoEnrollment *gal;
} Candidate;

typedef enum { EV_WAIT, EV_CAPTURED, EV_LIFT, EV_PROGRESS, EV_RETRY } EvKind;
typedef struct {
  FpiDeviceGxfp51b7 *self;
  guint serial, num;
  EvKind kind;
} Event;

static void rust_log_cb(int level, const char *msg) {
  if (!msg)
    return;
  if (level <= 0)
    fp_dbg("%s", msg);
  else
    fp_warn("%s", msg);
}

static void print_entry_free(PrintEntry *e) {
  if (!e)
    return;
  g_clear_object(&e->print);
  g_clear_pointer(&e->data, g_variant_unref);
  g_free(e);
}

static void result_free(Result *r) {
  if (!r)
    return;
  g_clear_pointer(&r->print, g_variant_unref);
  g_clear_object(&r->matched);
  g_free(r);
}

static void request_free(Request *r) {
  if (!r)
    return;
  g_free(r->user);
  g_clear_pointer(&r->entries, g_ptr_array_unref);
  g_free(r);
}

static void candidate_free(Candidate *c) {
  if (!c)
    return;
  g_clear_pointer(&c->gal, goodix_chicago_enrollment_free);
  g_clear_pointer(&c->pre, goodix_chicago_preprocessor_free);
  g_clear_pointer(&c->cal, g_bytes_unref);
  g_clear_pointer(&c->base_data, g_variant_unref);
  g_clear_object(&c->print);
  g_free(c);
}

static gboolean event_on_main(gpointer data) {
  Event *e = data;
  FpDevice *dev = FP_DEVICE(e->self);
  FpiDeviceAction act = fpi_device_get_current_action(dev);
  static const gchar *const msgs[] = {"Cover the sensor fully and try again",
                                      "Move the finger lower",
                                      "Move the finger higher",
                                      "Move the finger right",
                                      "Move the finger left",
                                      "Press finger firmly and try again"};
  if (e->serial == e->self->serial && !e->self->suspended &&
      (act == FPI_DEVICE_ACTION_ENROLL || act == FPI_DEVICE_ACTION_VERIFY ||
       act == FPI_DEVICE_ACTION_IDENTIFY)) {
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
          (e->num >= 1 && e->num <= 4) || e->num == 0
              ? FP_DEVICE_RETRY_CENTER_FINGER
              : FP_DEVICE_RETRY_GENERAL,
          "%s", e->num < G_N_ELEMENTS(msgs) ? msgs[e->num] : msgs[0]);
      if (act == FPI_DEVICE_ACTION_ENROLL)
        fpi_device_enroll_progress(dev, (gint)e->self->completed, NULL, err);
      else if (act == FPI_DEVICE_ACTION_VERIFY)
        fpi_device_verify_report(dev, FPI_MATCH_ERROR, NULL, err);
      else
        fpi_device_identify_report(dev, NULL, NULL, err);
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

static Candidate *decode_candidate(PrintEntry *entry, GError **error) {
  gsize in_len = 0;
  const uint8_t *in_p = g_variant_get_fixed_array(entry->data, &in_len, 1);
  uint8_t *cal_b = g_malloc(MAX_PART), *gal_b = g_malloc(MAX_PART);
  size_t cal_len = MAX_PART, gal_len = MAX_PART;
  Candidate *cand = g_new0(Candidate, 1);
  cand->print = g_object_ref(entry->print);
  cand->base_data = g_variant_ref(entry->data);

  gboolean used_studied = FALSE;
  uint8_t *studied_b = g_malloc(MAX_PART);
  size_t studied_len =
      gxfp_study_load(in_p, in_len, studied_b, MAX_PART, get_study_dir());
  int rc = -1;
  if (studied_len > 0) {
    rc = gxfp_print_decode(studied_b, studied_len, cand->bg, cal_b, &cal_len,
                           gal_b, &gal_len);
    if (rc == 0)
      used_studied = TRUE;
    else {
      cal_len = MAX_PART;
      gal_len = MAX_PART;
    }
  }
  g_free(studied_b);
  if (rc != 0) {
    rc = gxfp_print_decode(in_p, in_len, cand->bg, cal_b, &cal_len, gal_b,
                           &gal_len);
  }
  if (rc != 0) {
    g_free(cal_b);
    g_free(gal_b);
    candidate_free(cand);
    g_set_error_literal(error, G_IO_ERROR, G_IO_ERROR_INVALID_DATA,
                        "Unsupported Chicago print");
    return NULL;
  }
  cand->cal = g_bytes_new_take(g_realloc(cal_b, cal_len), cal_len);
  cand->pre = goodix_chicago_preprocessor_new(cand->cal, cand->bg, error);
  if (cand->pre)
    cand->gal = goodix_chicago_enrollment_unpack(gal_b, gal_len, error);
  g_free(gal_b);
  if (!cand->pre || !cand->gal) {
    candidate_free(cand);
    return NULL;
  }
  fp_dbg("Decoded %s Chicago gallery (%u subtemplates)",
         used_studied ? "studied" : "base",
         goodix_chicago_enrollment_get_count(cand->gal));
  return cand;
}

static void apply_template_study(Candidate *cand,
                                 const GoodixChicagoRuntimeProbe *probe,
                                 const GoodixChicagoMatchTemplateResult *mr) {
  if (!cand || !probe || !mr || mr->score <= 0 || !mr->selected_index_known ||
      mr->selected_index < 0 || !mr->study_eligibility_known ||
      !mr->study_eligible) {
    return;
  }
  guint count = goodix_chicago_enrollment_get_count(cand->gal);
  if ((guint)mr->selected_index >= count || mr->study_relation_count != count) {
    fp_warn("Skipping templateStudy: invalid index=%d relations=%u gallery=%u",
            (int)mr->selected_index, mr->study_relation_count, count);
    return;
  }
  GError *study_err = NULL;
  gboolean updated = FALSE;
  if (count < goodix_chicago_enrollment_get_capacity(cand->gal)) {
    updated = goodix_chicago_enrollment_append_study(
        cand->gal, goodix_chicago_runtime_probe_get_view(probe),
        (guint)mr->selected_index, mr->study_relations,
        mr->study_relation_count, NULL, &study_err);
  } else {
    g_autofree GoodixChicagoRelation *rels = g_memdup2(
        mr->study_relations, mr->study_relation_count * sizeof(*rels));
    guint repl = G_MAXUINT;
    if (goodix_chicago_enrollment_select_capacity_replacement(
            cand->gal, goodix_chicago_runtime_probe_get_view(probe),
            (guint)mr->selected_index, rels, mr->study_relation_count,
            goodix_chicago_match_build_capacity_relation, &repl) &&
        repl != G_MAXUINT) {
      updated = goodix_chicago_enrollment_replace_study(
          cand->gal, goodix_chicago_runtime_probe_get_view(probe),
          (guint)mr->selected_index, repl, rels, mr->study_relation_count,
          &study_err);
    }
  }
  if (study_err) {
    fp_warn("templateStudy mutation skipped: %s", study_err->message);
    g_clear_error(&study_err);
    return;
  }
  if (!updated)
    return;

  g_autoptr(GBytes) gb = goodix_chicago_enrollment_pack(cand->gal, &study_err);
  if (!gb) {
    fp_warn("templateStudy pack failed: %s",
            study_err ? study_err->message : "unknown");
    g_clear_error(&study_err);
    return;
  }
  gsize cl = 0, gl = 0, base_len = 0;
  const uint8_t *cal_data = g_bytes_get_data(cand->cal, &cl);
  const uint8_t *gal_data = g_bytes_get_data(gb, &gl);
  const uint8_t *base_data =
      g_variant_get_fixed_array(cand->base_data, &base_len, 1);
  uint8_t *buf = g_malloc(MAX_PART);
  size_t n =
      gxfp_print_encode(cand->bg, cal_data, cl, gal_data, gl, buf, MAX_PART);
  if (n > 0 &&
      gxfp_study_save(base_data, base_len, buf, n, get_study_dir()) == 0) {
    fp_dbg("templateStudy persisted (%u -> %u subtemplates)", count,
           goodix_chicago_enrollment_get_count(cand->gal));
  }
  g_free(buf);
}

static gboolean candidate_same_preprocess(const Candidate *a,
                                          const Candidate *b) {
  return memcmp(a->bg, b->bg, sizeof(a->bg)) == 0 &&
         g_bytes_equal(a->cal, b->cal);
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
  GPtrArray *candidates = NULL;

  if (gxfp_prepare(req->user, req->kind == ACT_ENROLL ? bg : NULL) != 0) {
    g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_PERMISSION_DENIED,
                        "Account or configuration validation failed");
    goto fail;
  }

  if (req->kind == ACT_ENROLL) {
    fp_dbg("Starting enrollment for user %s", req->user);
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
        fp_dbg("Enrollment sample rejected (code=%d)", (int)reject);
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
        fp_dbg("Enrollment stage %u/12 (accepted=%d)", policy.used, acc);
        report(self, acc ? EV_PROGRESS : EV_RETRY,
               acc ? policy.used : pos_reject);
      }
      if (policy.used >= 12) {
        g_autoptr(GBytes) gb = goodix_chicago_enrollment_pack(gal, &error);
        if (!gb)
          goto fail;
        gsize cl = 0, gl = 0;
        const uint8_t *cal_data = g_bytes_get_data(cal, &cl);
        const uint8_t *gal_data = g_bytes_get_data(gb, &gl);
        uint8_t *buf = g_malloc(MAX_PART);
        size_t n = gxfp_print_encode(refreshed, cal_data, cl, gal_data, gl, buf,
                                     MAX_PART);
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
    candidates = g_ptr_array_new_with_free_func((GDestroyNotify)candidate_free);
    for (guint i = 0; i < req->entries->len; i++) {
      PrintEntry *entry = g_ptr_array_index(req->entries, i);
      GError *cand_err = NULL;
      Candidate *cand = decode_candidate(entry, &cand_err);
      if (!cand) {
        if (req->kind == ACT_VERIFY) {
          error = cand_err;
          goto fail;
        }
        fp_warn("Skipping incompatible print in identify gallery: %s",
                cand_err ? cand_err->message : "decode error");
        g_clear_error(&cand_err);
        continue;
      }
      g_ptr_array_add(candidates, cand);
    }
    if (candidates->len == 0) {
      g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_INVALID_DATA,
                          "No valid Chicago prints available");
      goto fail;
    }
    const uint16_t *scan_bg =
        ((Candidate *)g_ptr_array_index(candidates, 0))->bg;
    fp_dbg("Starting %s against %u candidate(s)",
           req->kind == ACT_IDENTIFY ? "identify" : "verify", candidates->len);
    gint64 deadline = g_get_monotonic_time() + 12 * G_TIME_SPAN_SECOND;
    while (g_get_monotonic_time() < deadline) {
      guint left = (guint)MAX(1, (deadline - g_get_monotonic_time()) /
                                     G_TIME_SPAN_SECOND);
      if (!acquire(self, scan_bg, 1, left, raw, &error))
        goto fail;
      gboolean any_probe = FALSE;
      gboolean saw_no_features = FALSE;
      gint32 best_score = 0;
      FpPrint *best_print = NULL;
      Candidate *best_cand = NULL;
      GoodixChicagoMatchTemplateResult best_mr;
      memset(&best_mr, 0, sizeof(best_mr));
      g_autoptr(GPtrArray) probes = g_ptr_array_new_with_free_func(
          (GDestroyNotify)goodix_chicago_runtime_probe_free);
      GPtrArray *probe_map = g_ptr_array_new();
      guint best_probe_idx = G_MAXUINT;

      for (guint i = 0; i < candidates->len; i++) {
        Candidate *cand = g_ptr_array_index(candidates, i);
        GoodixChicagoRuntimeProbe *probe = NULL;
        for (guint j = 0; j < i; j++) {
          if (candidate_same_preprocess(cand,
                                        g_ptr_array_index(candidates, j))) {
            probe = g_ptr_array_index(probe_map, j);
            break;
          }
        }
        if (!probe) {
          GoodixChicagoRuntimeReject reject =
              GOODIX_CHICAGO_RUNTIME_REJECT_NONE;
          probe = goodix_chicago_runtime_prepare_probe(cand->pre, raw, &reject,
                                                       &error);
          if (!probe) {
            if (error) {
              g_ptr_array_unref(probe_map);
              goto fail;
            }
            if (reject == GOODIX_CHICAGO_RUNTIME_REJECT_NO_FEATURES)
              saw_no_features = TRUE;
            g_ptr_array_add(probe_map, NULL);
            continue;
          }
          g_ptr_array_add(probes, probe);
        }
        g_ptr_array_add(probe_map, probe);
        any_probe = TRUE;
        GoodixChicagoMatchTemplateResult mr;
        goodix_chicago_match_template_type24(
            cand->gal, goodix_chicago_runtime_probe_get_view(probe),
            GOODIX_CHICAGO_RUNTIME_SELECTOR_THRESHOLD, &mr);
        fp_dbg("Candidate %u/%u match score=%d (study_eligible=%d)", i + 1,
               candidates->len, (int)mr.score, (int)mr.study_eligible);
        if (mr.score > best_score) {
          best_score = mr.score;
          best_print = cand->print;
          best_cand = cand;
          best_mr = mr;
          best_probe_idx = i;
        }
      }
      if (!any_probe) {
        g_ptr_array_unref(probe_map);
        fp_dbg("Low quality probe, requesting retry");
        report(self, EV_RETRY, saw_no_features ? 5 : 0);
        guint rem = (guint)MAX(1, (deadline - g_get_monotonic_time()) /
                                      G_TIME_SPAN_SECOND);
        if (!acquire(self, scan_bg, 0, rem, NULL, &error))
          goto fail;
        continue;
      }
      if (best_cand && best_probe_idx != G_MAXUINT) {
        GoodixChicagoRuntimeProbe *best_probe =
            g_ptr_array_index(probe_map, best_probe_idx);
        apply_template_study(best_cand, best_probe, &best_mr);
      }
      g_ptr_array_unref(probe_map);
      res->match = best_print != NULL;
      res->matched = best_print ? g_object_ref(best_print) : NULL;
      goto done;
    }
    g_set_error_literal(&error, G_IO_ERROR, G_IO_ERROR_TIMED_OUT,
                        "Verification deadline reached");
    goto fail;
  }

done:
  g_clear_pointer(&candidates, g_ptr_array_unref);
  g_clear_pointer(&deferred, goodix_chicago_runtime_probe_free);
  g_clear_pointer(&gal, goodix_chicago_enrollment_free);
  g_clear_pointer(&pre, goodix_chicago_preprocessor_free);
  g_clear_pointer(&cal, g_bytes_unref);
  g_task_return_pointer(task, res, (GDestroyNotify)result_free);
  return;
fail:
  g_clear_pointer(&candidates, g_ptr_array_unref);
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

static void deadline_cb(FpDevice *dev, gpointer user_data) {
  (void)user_data;
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)dev;
  self->timer = NULL;
  fp_dbg("Action deadline reached; cancelling capture");
  atomic_store(&self->cancelled, 1);
}

static void complete_task(FpiDeviceGxfp51b7 *self, GTask *task) {
  FpDevice *dev = FP_DEVICE(self);
  Request *req = g_task_get_task_data(task);
  GError *error = NULL;
  Result *res = g_task_propagate_pointer(task, &error);
  g_clear_pointer(&self->timer, g_source_destroy);
  self->serial++;
  fpi_device_report_finger_status(dev, FP_FINGER_STATUS_NONE);
  if (error) {
    fp_dbg("Action failed: %s", error->message);
    fpi_device_action_error(dev, error);
    return;
  }
  if (req->kind == ACT_ENROLL) {
    FpPrint *print = NULL;
    fpi_device_get_enroll_data(dev, &print);
    fpi_print_set_type(print, FPI_PRINT_RAW);
    fpi_print_set_device_stored(print, FALSE);
    g_object_set(print, "fpi-data", res->print, NULL);
    fpi_device_enroll_complete(dev, g_object_ref(print), NULL);
  } else if (req->kind == ACT_VERIFY) {
    fpi_device_verify_report(
        dev, res->match ? FPI_MATCH_SUCCESS : FPI_MATCH_FAIL, NULL, NULL);
    fpi_device_verify_complete(dev, NULL);
  } else {
    fpi_device_identify_report(dev, res->matched, NULL, NULL);
    fpi_device_identify_complete(dev, NULL);
  }
  result_free(res);
}

static void finished(GObject *object, GAsyncResult *async, gpointer unused) {
  (void)unused;
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)object;
  GTask *task = G_TASK(async);
  if (self->suspended) {
    fp_dbg("Parking task completion until resume");
    g_clear_object(&self->deferred_task);
    self->deferred_task = g_object_ref(task);
    return;
  }
  complete_task(self, task);
}

static gboolean extract_print_entry(FpPrint *print, PrintEntry **out) {
  GVariant *v = NULL;
  g_object_get(print, "fpi-data", &v, NULL);
  gsize len = 0;
  if (!v || !g_variant_is_of_type(v, G_VARIANT_TYPE("ay")) ||
      !g_variant_get_fixed_array(v, &len, 1) || !len || len > MAX_PART) {
    g_clear_pointer(&v, g_variant_unref);
    return FALSE;
  }
  PrintEntry *e = g_new0(PrintEntry, 1);
  e->print = g_object_ref(print);
  e->data = v;
  *out = e;
  return TRUE;
}

static void start(FpDevice *dev, ActionKind kind) {
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)dev;
  Request *req = g_new0(Request, 1);
  req->kind = kind;

  if (kind == ACT_ENROLL) {
    FpPrint *print = NULL;
    fpi_device_get_enroll_data(dev, &print);
    const gchar *user = print ? fp_print_get_username(print) : NULL;
    if (!user || !*user) {
      request_free(req);
      fpi_device_action_error(
          dev, fpi_device_error_new_msg(FP_DEVICE_ERROR_GENERAL,
                                        "An enrolled account is required"));
      return;
    }
    req->user = g_strdup(user);
  } else if (kind == ACT_VERIFY) {
    FpPrint *print = NULL;
    fpi_device_get_verify_data(dev, &print);
    const gchar *user = print ? fp_print_get_username(print) : NULL;
    if (!user || !*user) {
      request_free(req);
      fpi_device_action_error(
          dev, fpi_device_error_new_msg(FP_DEVICE_ERROR_GENERAL,
                                        "An enrolled account is required"));
      return;
    }
    PrintEntry *e = NULL;
    if (!extract_print_entry(print, &e)) {
      request_free(req);
      fpi_device_action_error(
          dev, fpi_device_error_new(FP_DEVICE_ERROR_DATA_INVALID));
      return;
    }
    req->user = g_strdup(user);
    req->entries =
        g_ptr_array_new_with_free_func((GDestroyNotify)print_entry_free);
    g_ptr_array_add(req->entries, e);
  } else {
    GPtrArray *prints = NULL;
    fpi_device_get_identify_data(dev, &prints);
    if (!prints || prints->len == 0) {
      request_free(req);
      fpi_device_action_error(
          dev, fpi_device_error_new(FP_DEVICE_ERROR_DATA_INVALID));
      return;
    }
    req->entries =
        g_ptr_array_new_with_free_func((GDestroyNotify)print_entry_free);
    for (guint i = 0; i < prints->len; i++) {
      FpPrint *p = g_ptr_array_index(prints, i);
      const gchar *u = p ? fp_print_get_username(p) : NULL;
      if (!u || !*u)
        continue;
      if (!req->user)
        req->user = g_strdup(u);
      else if (g_strcmp0(req->user, u) != 0)
        continue;
      PrintEntry *e = NULL;
      if (extract_print_entry(p, &e))
        g_ptr_array_add(req->entries, e);
    }
    if (!req->user || req->entries->len == 0) {
      request_free(req);
      fpi_device_action_error(
          dev, fpi_device_error_new(FP_DEVICE_ERROR_DATA_INVALID));
      return;
    }
  }

  atomic_store(&self->cancelled, 0);
  self->serial++;
  self->completed = 0;
  g_clear_pointer(&self->timer, g_source_destroy);
  self->timer = fpi_device_add_timeout(
      dev, (kind == ACT_ENROLL ? 660 : 30) * 1000, deadline_cb, NULL, NULL);
  GTask *task =
      g_task_new(self, fpi_device_get_cancellable(dev), finished, NULL);
  g_task_set_task_data(task, req, (GDestroyNotify)request_free);
  g_task_set_return_on_cancel(task, FALSE);
  g_task_run_in_thread(task, task_run);
  g_object_unref(task);
}

static void enroll(FpDevice *dev) { start(dev, ACT_ENROLL); }
static void verify(FpDevice *dev) { start(dev, ACT_VERIFY); }
static void identify(FpDevice *dev) { start(dev, ACT_IDENTIFY); }
static void cancel(FpDevice *dev) {
  fp_dbg("Cancellation requested");
  atomic_store(&((FpiDeviceGxfp51b7 *)dev)->cancelled, 1);
}

static void suspend(FpDevice *dev) {
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)dev;
  fp_dbg("Suspend requested; stopping active capture until resume");
  self->suspended = TRUE;
  atomic_store(&self->cancelled, 1);
  fpi_device_suspend_complete(dev, NULL);
}

static void resume(FpDevice *dev) {
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)dev;
  fp_dbg("Resume requested");
  self->suspended = FALSE;
  fpi_device_resume_complete(dev, NULL);
  if (self->deferred_task) {
    GTask *task = g_steal_pointer(&self->deferred_task);
    complete_task(self, task);
    g_object_unref(task);
  }
}

static void probe(FpDevice *dev) {
  const gchar *env = fpi_device_get_virtual_env(dev);
#ifdef GXFP_TEST_MOCK
  if (g_strcmp0(env, "mock") == 0) {
    fp_dbg("Probed GXFP51B7 mock sensor");
    fpi_device_probe_complete(dev, "gxfp51b7-ec-chicagohs",
                              "GXFP51B7 mock sensor", NULL);
    return;
  }
#endif
  gboolean valid_dev = (g_strcmp0(env, "/dev/gxfp51b7") == 0 ||
                        g_strcmp0(env, "/dev/goodix_bios_sealed") == 0);
  if (geteuid() != 0 || !valid_dev ||
      !g_file_test("/sys/bus/acpi/devices/GXFP51B7:00", G_FILE_TEST_IS_DIR)) {
    fpi_device_probe_complete(
        dev, NULL, NULL, fpi_device_error_new(FP_DEVICE_ERROR_NOT_SUPPORTED));
    return;
  }
  fp_dbg("Probed GXFP51B7 sensor via %s", env);
  fpi_device_probe_complete(dev, "gxfp51b7-ec-chicagohs",
                            "GXFP51B7 fingerprint sensor", NULL);
}

static void open_dev(FpDevice *dev) { fpi_device_open_complete(dev, NULL); }
static void close_dev(FpDevice *dev) {
  FpiDeviceGxfp51b7 *self = (FpiDeviceGxfp51b7 *)dev;
  g_clear_pointer(&self->timer, g_source_destroy);
  g_clear_object(&self->deferred_task);
  self->suspended = FALSE;
  fpi_device_close_complete(dev, NULL);
}

static void fpi_device_gxfp51b7_init(FpiDeviceGxfp51b7 *self) { (void)self; }

static void fpi_device_gxfp51b7_class_init(FpiDeviceGxfp51b7Class *klass) {
  static const FpIdEntry ids[] = {{.virtual_envvar = "FP_GXFP51B7_DEVICE"},
                                  {.virtual_envvar = NULL}};
  gxfp_set_logger(rust_log_cb);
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
  klass->identify = identify;
  klass->cancel = cancel;
  klass->suspend = suspend;
  klass->resume = resume;
  fpi_device_class_auto_initialize_features(klass);
}

GType fpi_tod_shared_driver_get_type(void) {
  return fpi_device_gxfp51b7_get_type();
}
