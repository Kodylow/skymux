#include <jni.h>
#include <stdlib.h>
#include "skymux.h"

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_start(JNIEnv *env, jobject thiz, jstring config_json) {
    (void)thiz;
    const char *cfg = (*env)->GetStringUTFChars(env, config_json, NULL);
    if (!cfg) return -1;
    int32_t rc = skymux_start(cfg);
    (*env)->ReleaseStringUTFChars(env, config_json, cfg);
    return (jint)rc;
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_attachTun(JNIEnv *env, jobject thiz, jint fd, jstring options_json) {
    (void)thiz;
    const char *options = (*env)->GetStringUTFChars(env, options_json, NULL);
    // Without options the call fails, but it still closes fd.
    int32_t rc = skymux_attach_tun((int32_t)fd, options);
    if (options) (*env)->ReleaseStringUTFChars(env, options_json, options);
    return (jint)rc;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_statusJson(JNIEnv *env, jobject thiz) {
    (void)thiz;
    char *json = skymux_status_json();
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_diagnosticsJson(JNIEnv *env, jobject thiz) {
    (void)thiz;
    char *json = skymux_diagnostics_json();
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_runAbProbe(JNIEnv *env, jobject thiz, jstring target_url, jint rounds) {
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
Java_dev_skymux_engine_SkyMuxBridge_lastError(JNIEnv *env, jobject thiz) {
    (void)thiz;
    char *err = skymux_last_error();
    if (!err) return NULL;
    jstring out = (*env)->NewStringUTF(env, err);
    skymux_free_string(err);
    return out;
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_savePage(JNIEnv *env, jobject thiz, jstring url, jstring user_agent, jstring accept_language) {
    (void)thiz;
    jint rc = -1;
    const char *c_url = (*env)->GetStringUTFChars(env, url, NULL);
    const char *c_agent = c_url ? (*env)->GetStringUTFChars(env, user_agent, NULL) : NULL;
    const char *c_language = c_agent ? (*env)->GetStringUTFChars(env, accept_language, NULL) : NULL;
    if (c_language) {
        rc = (jint)skymux_save_page(c_url, c_agent, c_language);
        (*env)->ReleaseStringUTFChars(env, accept_language, c_language);
    }
    if (c_agent) (*env)->ReleaseStringUTFChars(env, user_agent, c_agent);
    if (c_url) (*env)->ReleaseStringUTFChars(env, url, c_url);
    return rc;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_savedPagesJson(JNIEnv *env, jobject thiz, jstring dir) {
    (void)thiz;
    const char *c_dir = (*env)->GetStringUTFChars(env, dir, NULL);
    if (!c_dir) return NULL;
    char *json = skymux_saved_pages_json(c_dir);
    (*env)->ReleaseStringUTFChars(env, dir, c_dir);
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_savedPageJson(JNIEnv *env, jobject thiz, jstring dir, jstring url) {
    (void)thiz;
    char *json = NULL;
    const char *c_dir = (*env)->GetStringUTFChars(env, dir, NULL);
    const char *c_url = c_dir ? (*env)->GetStringUTFChars(env, url, NULL) : NULL;
    if (c_url) {
        json = skymux_saved_page_json(c_dir, c_url);
        (*env)->ReleaseStringUTFChars(env, url, c_url);
    }
    if (c_dir) (*env)->ReleaseStringUTFChars(env, dir, c_dir);
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_packJson(JNIEnv *env, jobject thiz, jstring dir) {
    (void)thiz;
    const char *c_dir = (*env)->GetStringUTFChars(env, dir, NULL);
    if (!c_dir) return NULL;
    char *json = skymux_pack_json(c_dir);
    (*env)->ReleaseStringUTFChars(env, dir, c_dir);
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_pack(JNIEnv *env, jobject thiz, jstring config_json, jstring user_agent, jstring accept_language, jboolean is_metered) {
    (void)thiz;
    char *json = NULL;
    const char *c_config = (*env)->GetStringUTFChars(env, config_json, NULL);
    const char *c_agent = c_config ? (*env)->GetStringUTFChars(env, user_agent, NULL) : NULL;
    const char *c_language = c_agent ? (*env)->GetStringUTFChars(env, accept_language, NULL) : NULL;
    if (c_language) {
        json = skymux_pack(c_config, c_agent, c_language, is_metered == JNI_TRUE);
        (*env)->ReleaseStringUTFChars(env, accept_language, c_language);
    }
    if (c_agent) (*env)->ReleaseStringUTFChars(env, user_agent, c_agent);
    if (c_config) (*env)->ReleaseStringUTFChars(env, config_json, c_config);
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_stopPacking(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    skymux_pack_stop();
}

/* Calls a function that takes a folder and another string. */
static jint with_folder(JNIEnv *env, jstring dir, jstring text,
                        int32_t (*call)(const char *dir, const char *text)) {
    jint rc = -1;
    const char *c_dir = (*env)->GetStringUTFChars(env, dir, NULL);
    if (!c_dir) return rc;
    const char *c_text = (*env)->GetStringUTFChars(env, text, NULL);
    if (c_text) {
        rc = (jint)call(c_dir, c_text);
        (*env)->ReleaseStringUTFChars(env, text, c_text);
    }
    (*env)->ReleaseStringUTFChars(env, dir, c_dir);
    return rc;
}

/* Everything that someone asked for, in one file. */
static int32_t send_all_pages(const char *dir, const char *path) {
    return skymux_send_pages(dir, NULL, path);
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_isPageSaved(JNIEnv *env, jobject thiz, jstring dir, jstring url) {
    (void)thiz;
    return with_folder(env, dir, url, skymux_is_page_saved);
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_packChange(JNIEnv *env, jobject thiz, jstring dir, jstring change_json) {
    (void)thiz;
    return with_folder(env, dir, change_json, skymux_pack_change);
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_removeSavedPage(JNIEnv *env, jobject thiz, jstring dir, jstring url) {
    (void)thiz;
    return with_folder(env, dir, url, skymux_remove_saved_page);
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_sendPages(JNIEnv *env, jobject thiz, jstring dir, jstring url, jstring path) {
    (void)thiz;
    if (!url) return with_folder(env, dir, path, send_all_pages);
    jint rc = -1;
    const char *c_dir = (*env)->GetStringUTFChars(env, dir, NULL);
    const char *c_url = c_dir ? (*env)->GetStringUTFChars(env, url, NULL) : NULL;
    const char *c_path = c_url ? (*env)->GetStringUTFChars(env, path, NULL) : NULL;
    if (c_path) {
        rc = (jint)skymux_send_pages(c_dir, c_url, c_path);
        (*env)->ReleaseStringUTFChars(env, path, c_path);
    }
    if (c_url) (*env)->ReleaseStringUTFChars(env, url, c_url);
    if (c_dir) (*env)->ReleaseStringUTFChars(env, dir, c_dir);
    return rc;
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_receivePages(JNIEnv *env, jobject thiz, jstring dir, jstring path) {
    (void)thiz;
    char *json = NULL;
    const char *c_dir = (*env)->GetStringUTFChars(env, dir, NULL);
    const char *c_path = c_dir ? (*env)->GetStringUTFChars(env, path, NULL) : NULL;
    if (c_path) {
        json = skymux_receive_pages(c_dir, c_path);
        (*env)->ReleaseStringUTFChars(env, path, c_path);
    }
    if (c_dir) (*env)->ReleaseStringUTFChars(env, dir, c_dir);
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_networkEvent(JNIEnv *env, jobject thiz, jint event) {
    (void)env;
    (void)thiz;
    skymux_network_event((int32_t)event);
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_useFastNames(JNIEnv *env, jobject thiz, jboolean on) {
    (void)env;
    (void)thiz;
    skymux_use_fast_names(on == JNI_TRUE ? 1 : 0);
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_loadNextPages(JNIEnv *env, jobject thiz, jboolean on) {
    (void)env;
    (void)thiz;
    skymux_load_next_pages(on == JNI_TRUE ? 1 : 0);
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_shareLearning(JNIEnv *env, jobject thiz, jboolean share) {
    (void)env;
    (void)thiz;
    skymux_share_learning(share == JNI_TRUE ? 1 : 0);
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_useExtraNetwork(JNIEnv *env, jobject thiz, jstring options_json) {
    (void)thiz;
    if (!options_json) return (jint)skymux_use_extra_network(NULL);
    const char *options = (*env)->GetStringUTFChars(env, options_json, NULL);
    if (!options) return -1;
    int32_t rc = skymux_use_extra_network(options);
    (*env)->ReleaseStringUTFChars(env, options_json, options);
    return (jint)rc;
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_useDnsServers(JNIEnv *env, jobject thiz, jstring servers_json) {
    (void)thiz;
    if (!servers_json) return -1;
    const char *servers = (*env)->GetStringUTFChars(env, servers_json, NULL);
    if (!servers) return -1;
    int32_t rc = skymux_use_dns_servers(servers);
    (*env)->ReleaseStringUTFChars(env, servers_json, servers);
    return (jint)rc;
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_setDirectSites(JNIEnv *env, jobject thiz, jstring sites_json) {
    (void)thiz;
    if (!sites_json) return -1;
    const char *sites = (*env)->GetStringUTFChars(env, sites_json, NULL);
    if (!sites) return -1;
    int32_t rc = skymux_set_direct_sites(sites);
    (*env)->ReleaseStringUTFChars(env, sites_json, sites);
    return (jint)rc;
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_stop(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    skymux_stop();
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_recordWifi(JNIEnv *env, jobject thiz, jstring dir, jstring context_json) {
    (void)thiz;
    const char *dir_cstr = (*env)->GetStringUTFChars(env, dir, NULL);
    if (!dir_cstr) return NULL;
    const char *context_cstr = (*env)->GetStringUTFChars(env, context_json, NULL);
    if (!context_cstr) {
        (*env)->ReleaseStringUTFChars(env, dir, dir_cstr);
        return NULL;
    }
    char *json = skymux_record_wifi(dir_cstr, context_cstr);
    (*env)->ReleaseStringUTFChars(env, context_json, context_cstr);
    (*env)->ReleaseStringUTFChars(env, dir, dir_cstr);
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_recordStep(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    return (jint)skymux_record_step();
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_stopRecording(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    skymux_record_stop();
}

JNIEXPORT jstring JNICALL
Java_dev_skymux_engine_SkyMuxBridge_fix(JNIEnv *env, jobject thiz, jstring options_json) {
    (void)thiz;
    const char *options_cstr = (*env)->GetStringUTFChars(env, options_json, NULL);
    if (!options_cstr) return NULL;
    char *json = skymux_fix(options_cstr);
    (*env)->ReleaseStringUTFChars(env, options_json, options_cstr);
    if (!json) return NULL;
    jstring out = (*env)->NewStringUTF(env, json);
    skymux_free_string(json);
    return out;
}

JNIEXPORT jint JNICALL
Java_dev_skymux_engine_SkyMuxBridge_fixStep(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    return (jint)skymux_fix_step();
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_stopFixing(JNIEnv *env, jobject thiz) {
    (void)env;
    (void)thiz;
    skymux_fix_stop();
}

JNIEXPORT void JNICALL
Java_dev_skymux_engine_SkyMuxBridge_fixTraffic(JNIEnv *env, jobject thiz, jlong received, jlong sent) {
    (void)env;
    (void)thiz;
    skymux_fix_traffic((uint64_t)received, (uint64_t)sent);
}
