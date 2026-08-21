package com.stream.client

import android.app.Application
import android.os.Build
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONArray
import org.json.JSONObject
import uniffi.stream_mobile.MobileClient
import uniffi.stream_mobile.MobileEvents

data class Computer(
    val deviceId: String,
    val name: String,
    val platform: String,
    val online: Boolean,
    val lastSeen: Long,
    val paired: Boolean,
)

/** The host platforms a computer can be set up on. */
enum class HostOs(val label: String, val available: Boolean) {
    Linux("Linux", true),
    Mac("Mac", true),

    /** No Windows capture backend exists yet, so there is nothing to install. */
    Windows("Windows", false),
}

/**
 * Where the "add a computer" flow has got to.
 *
 * Setup is a conversation with a machine that is not here yet, so it has to be
 * a state machine rather than a dialog: the user leaves the app, runs a
 * command elsewhere, and comes back — and the screen has to still be right
 * when they do.
 */
sealed interface Setup {
    /** Not setting anything up. */
    data object Idle : Setup

    /** Choosing which kind of computer. */
    data object ChooseOs : Setup

    /** Asked the service for a code; nothing to show yet. */
    data class Opening(val os: HostOs) : Setup

    /** Showing the command. Nobody has run it yet. */
    data class Command(val os: HostOs, val command: String, val code: String) : Setup

    /** A computer ran it. Verifying, then pairing. */
    data class Claimed(val name: String) : Setup

    data class Failed(val reason: String) : Setup

    /** Typing the six digits an already-installed host is showing. */
    data class SixDigits(val error: String? = null) : Setup
}

/** App-lifetime holder of the Rust core and its event stream. */
class StreamApp : Application(), MobileEvents {

    lateinit var core: MobileClient
        private set

    val computers = MutableStateFlow<List<Computer>>(emptyList())
    val pairingResult = MutableStateFlow<Pair<Boolean, String>?>(null) // success, message
    val setup = MutableStateFlow<Setup>(Setup.Idle)

    /**
     * A computer that just finished pairing and has not been opened yet.
     * Finishing setup should land you *in* the computer you just set up, not
     * back on a list with a new tile — but it cannot be connected to until it
     * comes online, so the intent is parked here until presence catches up.
     */
    val openWhenOnline = MutableStateFlow<String?>(null)
    val sessionReady = MutableStateFlow<String?>(null) // device_id
    val sessionEnded = MutableStateFlow<Pair<String, String>?>(null)
    val status = MutableStateFlow("")

    override fun onCreate() {
        super.onCreate()
        val seed = SecureSeedStore(this).loadOrCreate()
        core = MobileClient(
            apiBase = System.getenv("STREAM_API") ?: BuildConfigApi.API_BASE,
            deviceName = deviceName(),
            dataDir = filesDir.absolutePath,
            seed = seed,
            events = this,
        )
    }

    private fun deviceName(): String {
        val model = Build.MODEL ?: "Android"
        return android.provider.Settings.Global.getString(contentResolver, "device_name") ?: model
    }

    override fun onEvent(kind: String, json: String) {
        when (kind) {
            "computers" -> {
                val arr = JSONArray(json)
                computers.value = (0 until arr.length()).map { i ->
                    val o = arr.getJSONObject(i)
                    Computer(
                        deviceId = o.getString("device_id"),
                        name = o.getString("name"),
                        platform = o.getString("platform"),
                        online = o.getBoolean("online"),
                        lastSeen = o.optLong("last_seen"),
                        paired = o.getBoolean("paired"),
                    )
                }
            }
            "paired" -> {
                val o = JSONObject(json)
                pairingResult.value = true to o.optString("name")
                setup.value = Setup.Idle
                openWhenOnline.value = o.optString("device_id").ifEmpty { null }
                core.refresh()
            }
            "pairing_failed" -> {
                val reason = JSONObject(json).optString("reason")
                pairingResult.value = false to reason
                // Only meaningful while the six-digit sheet is up; the
                // enrollment flow reports through its own event.
                (setup.value as? Setup.SixDigits)?.let { setup.value = Setup.SixDigits(reason) }
            }
            "enrollment_opened" -> {
                val o = JSONObject(json)
                val os = (setup.value as? Setup.Opening)?.os ?: HostOs.Linux
                setup.value = Setup.Command(os = os, command = o.getString("install_unix"), code = o.getString("code"))
            }
            "enrollment_claimed" -> setup.value = Setup.Claimed(JSONObject(json).optString("name"))
            "enrollment_failed" -> setup.value = Setup.Failed(JSONObject(json).optString("reason"))
            "session_ready" -> sessionReady.value = JSONObject(json).getString("device_id")
            "session_ended" -> {
                val o = JSONObject(json)
                sessionEnded.value = o.getString("device_id") to o.optString("reason")
            }
            "registered" -> status.value = "ready"
            "error" -> status.value = JSONObject(json).optString("message")
        }
    }
}

/** Compile-time service endpoint default; override with the STREAM_API env var (adb shell setprop replaced by env in tests). */
object BuildConfigApi {
    /** The deployed control plane — `services/edge`, on Cloudflare. */
    const val API_BASE = "https://stream.c0di.com"
}
