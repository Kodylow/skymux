#include <jni.h>
#include <stdlib.h>
#include "skymux.h"

JNIEXPORT jint JNICALL
Java_dev_skymux_SkyMuxBridge_start(JNIEnv *env, jobject thiz, jstring config_json) {
    (void)thiz;
    const char *cfg = (*env)->GetStringUTFChars(env, config_json, NULL);
    if (!cfg) return -1;
    int32_t rc = skymux_start(cfg);
    (*env)->ReleaseStringUTFChars(env, config_json, cfg);
    return (jint)rc;
}

JNIEXPORT jint JNICALL
Java_dev_skymux_SkyMuxBridge_attachTun(JNIEnv *env, jobject thiz, jint fd, jstring options_json) {
    (void)thiz;
    const char *options = (*env)->GetStringUTFChars(env, options_json, NULL);
    // Without options the call fails, but it still closes fd.
    int32_t rc = skymux_attach_tun((int32_t)fd, options);
    if (options) (*env)->ReleaseStringUTFChars(env, options_json, options);
    return (jint)rc;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_SkyMuxBridge_statusJson(JNIEnv *env, jobject thiz) {
    (void)thiz;
    char *json = skymux_status_json();
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_SkyMuxBridge_diagnosticsJson(JNIEnv *env, jobject thiz) {
    (void)thiz;
    char *json = skymux_diagnostics_json();
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_SkyMuxBridge_runAbProbe(JNIEnv *env, jobject thiz, jstring target_url, jint rounds) {
    (void)thiz;
    const char *url_cstr = NULL;
    if (target_url != NULL) {
        url_cstr = (*env)->GetStringUTFChars(env, target_url, NULL);
        if (!url_cstr) return NULL;
    }
    uint32_t safe_rounds = rounds > 0 ? (uint32_t)rounds : 0u;
    char *json = skymux_run_ab_probe(url_cstr, safe_rounds);
    if (url_cstr != NULL) {
        (*env)->ReleaseStringUTFChars(env, target_url, url_cstr);
    }
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_SkyMuxBridge_lastError(JNIEnv *env, jobject thiz) {
    (void)thiz;
    char *err = skymux_last_error();
    if (!err) return NULL;
    jstring out = (*env)->NewStringUTF(env, err);
    skymux_free_string(err);
    return out;
}

JNIEXPORT void JNICALL
Java_dev_skymux_SkyMuxBridge_networkEvent(JNIEnv *env, jobject thiz, jint event) {
    (void)env;
    (void)thiz;
    skymux_network_event((int32_t)event);
}

JNIEXPORT void JNICALL
Java_dev_skymux_SkyMuxBridge_stop(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    skymux_stop();
}
