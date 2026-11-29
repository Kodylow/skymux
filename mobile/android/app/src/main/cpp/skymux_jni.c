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
Java_dev_skymux_SkyMuxBridge_lastError(JNIEnv *env, jobject thiz) {
    (void)thiz;
    char *err = skymux_last_error();
    if (!err) return NULL;
    jstring out = (*env)->NewStringUTF(env, err);
    skymux_free_string(err);
    return out;
}

JNIEXPORT void JNICALL
Java_dev_skymux_SkyMuxBridge_stop(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    skymux_stop();
}
