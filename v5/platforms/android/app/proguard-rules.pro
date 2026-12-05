# Keep JNI callbacks invoked from Rust sw-ffi / silkwarp_jni.cpp
-keep class com.silkwarp.v5.SilkWarpCallbacks { *; }
-keep class com.silkwarp.v5.SilkWarpNative { *; }
-keep class com.silkwarp.v5.MainActivity { *; }
