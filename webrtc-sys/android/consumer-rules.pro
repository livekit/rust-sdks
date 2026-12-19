# WebRTC's generated JNI wrappers call annotated members by their original
# class, method and descriptor names, including the codec factory/decoder chain.
-keepclasseswithmembers,includedescriptorclasses class ** {
    @livekit.org.webrtc.CalledByNative <methods>;
}
-keepclasseswithmembers,includedescriptorclasses class ** {
    @livekit.org.webrtc.CalledByNativeUnchecked <methods>;
}
# JNI-zero is part of the same artifact and runs during InitVM. Its annotations
# can also appear on classes outside the jni_zero package.
-keepclasseswithmembers,includedescriptorclasses class ** {
    @livekit.org.jni_zero.CalledByNative <methods>;
}
-keepclasseswithmembers,includedescriptorclasses class ** {
    @livekit.org.jni_zero.CalledByNativeUnchecked <methods>;
}
-keepclasseswithmembers,includedescriptorclasses class ** {
    @livekit.org.jni_zero.CalledByNativeForTesting <methods>;
}
-keepclasseswithmembers,includedescriptorclasses class ** {
    @livekit.org.jni_zero.AccessedByNative <fields>;
}

# Include generated native dispatchers anywhere in the relocated SDK.
-keepclasseswithmembers,includedescriptorclasses class livekit.** {
    native <methods>;
}

# Additional lookups made directly by the Rust/C++ bridge.
-keep class livekit.org.webrtc.ContextUtils {
    public static void initialize(android.content.Context);
}
-keep,includedescriptorclasses class livekit.org.webrtc.DefaultVideoEncoderFactory {
    public <init>(livekit.org.webrtc.EglBase$Context, boolean, boolean);
}
-keep,includedescriptorclasses class livekit.org.webrtc.WrappedVideoDecoderFactory {
    public <init>(livekit.org.webrtc.EglBase$Context);
}
-keep,includedescriptorclasses class livekit.org.webrtc.VideoFrame {
    public <init>(livekit.org.webrtc.VideoFrame$Buffer, int, long, long);
    public livekit.org.webrtc.VideoFrame$Buffer getBuffer();
    public void release();
}
-keep interface livekit.org.webrtc.VideoFrame$Buffer {
    public void retain();
    public void release();
}
-keep,includedescriptorclasses interface livekit.org.webrtc.VideoFrame$TextureBuffer {
    public int getTextureId();
    public livekit.org.webrtc.VideoFrame$TextureBuffer$Type getType();
    public android.graphics.Matrix getTransformMatrix();
}
-keep class livekit.org.webrtc.VideoFrame$TextureBuffer$Type {
    public int getGlTarget();
}
-keep class livekit.org.webrtc.RendererCommon {
    public static float[] convertMatrixFromAndroidGraphicsMatrix(android.graphics.Matrix);
}
