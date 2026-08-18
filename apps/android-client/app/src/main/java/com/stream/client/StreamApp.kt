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

/** App-lifetime holder of the Rust core and its event stream. */
class StreamApp : Application(), MobileEvents {

    lateinit var core: MobileClient
        private set

    val computers = MutableStateFlow<List<Computer>>(emptyList())
    val pairingResult = MutableStateFlow<Pair<Boolean, String>?>(null) // success, message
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
            "paired" -> pairingResult.value = true to JSONObject(json).optString("name")
            "pairing_failed" -> pairingResult.value = false to JSONObject(json).optString("reason")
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
    const val API_BASE = "https://api.stream.example.com"
}
