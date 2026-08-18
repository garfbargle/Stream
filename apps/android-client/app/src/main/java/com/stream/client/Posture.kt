package com.stream.client

import android.content.Context
import android.content.res.Configuration
import android.hardware.input.InputManager
import android.view.InputDevice

/** Device posture: drives UI density, controls, and input defaults. */
enum class Posture {
    /** Folded / small phone screen: touch-first, minimal chrome. */
    Phone,
    /** Unfolded Fold / tablet: richer controls, still touch-first. */
    Tablet,
    /** DeX or desktop-class environment: desktop behavior, keyboard shortcuts. */
    Desktop,
}

object PostureDetector {

    fun detect(context: Context): Posture {
        if (isDesktopMode(context)) return Posture.Desktop
        val sw = context.resources.configuration.smallestScreenWidthDp
        return if (sw >= 600) Posture.Tablet else Posture.Phone
    }

    /** DeX (Samsung) or any Android desktop-mode environment. */
    fun isDesktopMode(context: Context): Boolean {
        val cfg = context.resources.configuration
        // Samsung DeX sets UI_MODE_TYPE_DESK; ChromeOS/PC-like report the pc feature.
        val uiMode = cfg.uiMode and Configuration.UI_MODE_TYPE_MASK
        if (uiMode == Configuration.UI_MODE_TYPE_DESK) return true
        if (context.packageManager.hasSystemFeature("android.hardware.type.pc")) return true
        // Samsung-specific config field (present on DeX): reflect quietly.
        runCatching {
            val clazz = cfg.javaClass
            val field = clazz.getField("semDesktopModeEnabled")
            if (field.getInt(cfg) == 1) return true
        }
        return false
    }

    fun hasPhysicalKeyboard(context: Context): Boolean =
        context.resources.configuration.keyboard == Configuration.KEYBOARD_QWERTY ||
            anyDevice { it.sources and InputDevice.SOURCE_KEYBOARD == InputDevice.SOURCE_KEYBOARD && it.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC }

    fun hasPointer(): Boolean =
        anyDevice { it.sources and InputDevice.SOURCE_MOUSE == InputDevice.SOURCE_MOUSE || it.sources and InputDevice.SOURCE_TOUCHPAD == InputDevice.SOURCE_TOUCHPAD }

    private fun anyDevice(pred: (InputDevice) -> Boolean): Boolean =
        InputDevice.getDeviceIds().any { id -> InputDevice.getDevice(id)?.let(pred) == true }
}
