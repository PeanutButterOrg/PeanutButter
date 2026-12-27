# Release builds are shrunk and optimized (R8), not renamed: crash logs stay
# readable and nothing depends on a mapping file.
-dontobfuscate
-keepattributes SourceFile,LineNumberTable,*Annotation*,Signature,InnerClasses,EnclosingMethod

# Called from native code (JNI), which R8 can't see.
-keep class org.videolan.** { *; }
-keep class org.libtorrent4j.** { *; }
-keep class androidx.media3.decoder.ffmpeg.** { *; }
-keepclasseswithmembernames,includedescriptorclasses class * { native <methods>; }

# Optional desktop-Java parts of libraries, absent on Android.
-dontwarn javax.naming.**
-dontwarn org.videolan.**
-dontwarn org.libtorrent4j.**
