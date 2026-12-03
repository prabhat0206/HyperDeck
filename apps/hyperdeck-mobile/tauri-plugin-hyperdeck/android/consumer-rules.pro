-keep class com.prabhat.hyperdeck.plugin.** { *; }
-keep class com.prabhat.hyperdeck.panel.** { *; }
-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}
