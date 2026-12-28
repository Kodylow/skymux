package dev.skymux.engine

import java.lang.reflect.Modifier
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class SkyMuxBridgeTest {
    @Test
    fun jniBridgeContractMatchesNativeLibrary() {
        // Load without running <clinit> so System.loadLibrary("skymux_jni") is not invoked on the host JVM.
        val bridgeClass = Class.forName(
            "dev.skymux.engine.SkyMuxBridge",
            false,
            SkyMuxBridgeTest::class.java.classLoader
        )

        val instanceField = bridgeClass.getDeclaredField("INSTANCE")
        assertTrue("INSTANCE must be public", Modifier.isPublic(instanceField.modifiers))
        assertTrue("INSTANCE must be static", Modifier.isStatic(instanceField.modifiers))
        assertTrue("INSTANCE must be final", Modifier.isFinal(instanceField.modifiers))
        assertEquals(bridgeClass, instanceField.type)

        val expectedMethods = listOf(
            Triple("start", arrayOf<Class<*>>(String::class.java), Int::class.javaPrimitiveType),
            Triple(
                "attachTun",
                arrayOf<Class<*>>(Int::class.javaPrimitiveType!!, String::class.java),
                Int::class.javaPrimitiveType
            ),
            Triple("prepare", arrayOf<Class<*>>(String::class.java), Int::class.javaPrimitiveType),
            Triple("stopPreparing", emptyArray<Class<*>>(), Void.TYPE),
            Triple("statusJson", emptyArray<Class<*>>(), String::class.java),
            Triple("diagnosticsJson", emptyArray<Class<*>>(), String::class.java),
            Triple("lastError", emptyArray<Class<*>>(), String::class.java),
            Triple("networkEvent", arrayOf<Class<*>>(Int::class.javaPrimitiveType!!), Void.TYPE),
            Triple("loadNextPages", arrayOf<Class<*>>(Boolean::class.javaPrimitiveType!!), Void.TYPE),
            Triple("shareLearning", arrayOf<Class<*>>(Boolean::class.javaPrimitiveType!!), Void.TYPE),
            Triple("useExtraNetwork", arrayOf<Class<*>>(String::class.java), Int::class.javaPrimitiveType),
            Triple("stop", emptyArray<Class<*>>(), Void.TYPE),
        )

        for ((name, params, returnType) in expectedMethods) {
            val method = bridgeClass.getDeclaredMethod(name, *params)
            assertTrue("$name must be native", Modifier.isNative(method.modifiers))
            assertTrue("$name must be public", Modifier.isPublic(method.modifiers))
            assertEquals("$name return type mismatch", returnType, method.returnType)
        }
    }
}
