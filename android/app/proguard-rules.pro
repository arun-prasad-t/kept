-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}
-keep class app.kept.phone.MainActivity$KeptBridge { *; }
-keep class com.android.billingclient.** { *; }
-dontwarn com.android.billingclient.**
-keepattributes JavascriptInterface, *Annotation*
