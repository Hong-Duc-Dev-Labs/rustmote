package dev.rustmote.android

import android.accessibilityservice.AccessibilityService
import android.app.Service
import android.content.Intent
import android.inputmethodservice.InputMethodService
import android.os.IBinder
import android.view.accessibility.AccessibilityEvent

/** Phase 5 placeholder verifying manifest/FGS coexistence for Gate C. */
class ScreenCaptureService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null
}

/** Phase 5 placeholder verifying AccessibilityService coexistence for Gate C. */
class RemoteControlAccessibilityService : AccessibilityService() {
    override fun onAccessibilityEvent(event: AccessibilityEvent?) = Unit
    override fun onInterrupt() = Unit
}

/** Phase 5 placeholder verifying InputMethodService coexistence for Gate C. */
class RustmoteImeService : InputMethodService()
