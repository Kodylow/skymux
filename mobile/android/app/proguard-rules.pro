# Keep the JNI bridge object and all native methods so R8 does not rename,
# obfuscate, or strip symbols resolved by libskymux_jni.so.
-keep class dev.skymux.engine.SkyMuxBridge {
    public static final dev.skymux.engine.SkyMuxBridge INSTANCE;
    native <methods>;
}

-keepclasseswithmembernames,includedescriptorclasses class dev.skymux.** {
    native <methods>;
}
