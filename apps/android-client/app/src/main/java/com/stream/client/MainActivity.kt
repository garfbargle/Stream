package com.stream.client

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.horizontalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

private val Bg = Color(0xFF0D0F12)
private val Panel = Color(0xFF16191E)
private val PanelBorder = Color(0xFF22262D)
private val Dim = Color(0xFF8B929C)
private val Accent = Color(0xFF4F8CFF)
private val Ok = Color(0xFF46A758)
private val Bad = Color(0xFFE5484D)
private val Code = Color(0xFF0A0C0F)

class MainActivity : ComponentActivity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val app = application as StreamApp
        setContent {
            MaterialTheme(colorScheme = darkColorScheme(primary = Accent, background = Bg, surface = Panel)) {
                Home(app) { deviceId ->
                    startActivity(Intent(this, SessionActivity::class.java).putExtra("device_id", deviceId))
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        (application as StreamApp).core.refresh()
    }
}

@Composable
private fun Home(app: StreamApp, onConnect: (String) -> Unit) {
    val computers by app.computers.collectAsState()
    val setup by app.setup.collectAsState()
    val sessionReady by app.sessionReady.collectAsState()
    val openWhenOnline by app.openWhenOnline.collectAsState()
    val posture = remember { PostureDetector.detect(app) }
    val paired = computers.filter { it.paired }

    LaunchedEffect(sessionReady) {
        sessionReady?.let {
            app.sessionReady.value = null
            onConnect(it)
        }
    }
    // Finishing setup should land you in the computer you just set up. It
    // cannot be connected to until its host is online, so the intent waits
    // here for presence rather than failing at the moment of pairing.
    LaunchedEffect(openWhenOnline, computers) {
        val target = openWhenOnline ?: return@LaunchedEffect
        val c = computers.firstOrNull { it.deviceId == target && it.paired && it.online } ?: return@LaunchedEffect
        app.openWhenOnline.value = null
        app.core.connect(c.deviceId, 2560u, 1600u)
    }

    Surface(Modifier.fillMaxSize(), color = Bg) {
        Column(Modifier.fillMaxSize().padding(horizontal = if (posture == Posture.Phone) 16.dp else 28.dp)) {
            Row(Modifier.fillMaxWidth().padding(vertical = 18.dp), verticalAlignment = Alignment.CenterVertically) {
                Text("Stream", color = Color.White, fontSize = 17.sp, style = MaterialTheme.typography.titleMedium)
                Spacer(Modifier.weight(1f))
                if (paired.isNotEmpty()) {
                    Button(onClick = { app.setup.value = Setup.ChooseOs }) { Text("Add computer") }
                }
            }
            if (paired.isEmpty()) {
                FirstRun(Modifier.weight(1f), onStart = { app.setup.value = Setup.ChooseOs })
            } else {
                LazyVerticalGrid(
                    columns = GridCells.Adaptive(minSize = if (posture == Posture.Phone) 300.dp else 260.dp),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                    modifier = Modifier.weight(1f),
                ) {
                    items(paired, key = { it.deviceId }) { c ->
                        ComputerCard(
                            c,
                            onForget = { app.core.forget(c.deviceId) },
                            onConnect = { app.core.connect(c.deviceId, 2560u, 1600u) },
                        )
                    }
                }
            }
        }
    }

    if (setup !is Setup.Idle) {
        SetupSheet(
            state = setup,
            onPick = { os ->
                app.setup.value = Setup.Opening(os)
                app.core.startEnrollment()
            },
            onSixDigits = { app.setup.value = Setup.SixDigits() },
            onPair = { code -> app.core.pair(code) },
            onRetry = { app.setup.value = Setup.ChooseOs },
            onDismiss = {
                app.core.cancelEnrollment()
                app.setup.value = Setup.Idle
            },
        )
    }
}

/** What you see before you own any computers: an offer, not an instruction. */
@Composable
private fun FirstRun(modifier: Modifier, onStart: () -> Unit) {
    Column(
        modifier.fillMaxSize(),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
    ) {
        Text("Use a computer from here", color = Color.White, fontSize = 20.sp)
        Spacer(Modifier.height(8.dp))
        Text(
            "Set one up and it will show up here — ready to open,\nwhether you are at home or not.",
            color = Dim, fontSize = 13.sp, textAlign = TextAlign.Center, lineHeight = 19.sp,
        )
        Spacer(Modifier.height(22.dp))
        Button(onClick = onStart, contentPadding = PaddingValues(horizontal = 28.dp, vertical = 12.dp)) {
            Text("Set up a computer", fontSize = 15.sp)
        }
    }
}

@Composable
private fun ComputerCard(c: Computer, onConnect: () -> Unit, onForget: () -> Unit) {
    Card(colors = CardDefaults.cardColors(containerColor = Panel), border = BorderStroke(1.dp, PanelBorder)) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(c.name, color = Color.White, fontSize = 15.sp, modifier = Modifier.weight(1f), maxLines = 1)
                Text(if (c.online) "online" else "offline", color = if (c.online) Ok else Dim, fontSize = 11.sp)
            }
            Text(c.platform, color = Dim, fontSize = 12.sp)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(onClick = onConnect, enabled = c.online, modifier = Modifier.weight(1f), contentPadding = PaddingValues(vertical = 8.dp)) {
                    Text("Connect")
                }
                OutlinedButton(onClick = onForget, contentPadding = PaddingValues(horizontal = 14.dp, vertical = 8.dp)) {
                    Text("Forget", color = Dim)
                }
            }
        }
    }
}

// ------------------------------------------------------------------- setup

@Composable
private fun SetupSheet(
    state: Setup,
    onPick: (HostOs) -> Unit,
    onSixDigits: () -> Unit,
    onPair: (String) -> Unit,
    onRetry: () -> Unit,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = Panel,
        title = { Text(title(state), color = Color.White) },
        text = { Column(verticalArrangement = Arrangement.spacedBy(14.dp)) { Body(state, onPick, onSixDigits, onPair) } },
        confirmButton = {
            when (state) {
                is Setup.Failed -> Button(onClick = onRetry) { Text("Try again") }
                is Setup.SixDigits -> {}
                else -> {}
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(if (state is Setup.Command || state is Setup.Claimed) "Done later" else "Cancel", color = Dim)
            }
        },
    )
}

private fun title(state: Setup): String = when (state) {
    is Setup.ChooseOs -> "What kind of computer?"
    is Setup.Opening -> "Getting your command"
    is Setup.Command -> "Run this on your ${state.os.label}"
    is Setup.Claimed -> "Setting up ${state.name}"
    is Setup.Failed -> "Setup did not finish"
    is Setup.SixDigits -> "Enter the six digits"
    is Setup.Idle -> ""
}

@Composable
private fun Body(state: Setup, onPick: (HostOs) -> Unit, onSixDigits: () -> Unit, onPair: (String) -> Unit) {
    when (state) {
        is Setup.Idle -> {}

        is Setup.ChooseOs -> {
            HostOs.entries.forEach { os -> OsRow(os, onPick) }
            Spacer(Modifier.height(2.dp))
            Text(
                "Already installed Stream on that computer?",
                color = Dim, fontSize = 12.sp,
                modifier = Modifier.clickable(onClick = onSixDigits),
            )
        }

        is Setup.Opening -> Waiting("Asking for a setup code…")

        is Setup.Command -> {
            Text(
                "Open a terminal on your ${state.os.label} and paste this. " +
                    "It installs Stream and connects it to this phone.",
                color = Dim, fontSize = 13.sp, lineHeight = 18.sp,
            )
            CommandBox(state.command)
            Waiting("Waiting for your computer…")
            Text(
                "You can leave this screen — it keeps working. " +
                    "Setup code: ${grouped(state.code)}",
                color = Dim, fontSize = 11.sp, lineHeight = 16.sp,
            )
        }

        is Setup.Claimed -> Waiting("${state.name} answered. Verifying…")

        is Setup.Failed -> Text(state.reason, color = Bad, fontSize = 13.sp)

        is Setup.SixDigits -> SixDigitEntry(state.error, onPair)
    }
}

@Composable
private fun OsRow(os: HostOs, onPick: (HostOs) -> Unit) {
    val enabled = os.available
    Row(
        Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(if (enabled) Code else Color.Transparent)
            .then(if (enabled) Modifier.clickable { onPick(os) } else Modifier)
            .padding(horizontal = 14.dp, vertical = 14.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(os.label, color = if (enabled) Color.White else Dim, fontSize = 15.sp, modifier = Modifier.weight(1f))
        if (!enabled) Text("not yet", color = Dim, fontSize = 11.sp)
    }
}

/** The command, in full, with the one action that matters next to it. */
@Composable
private fun CommandBox(command: String) {
    val context = LocalContext.current
    var copied by remember(command) { mutableStateOf(false) }
    Column(
        Modifier.fillMaxWidth().clip(RoundedCornerShape(10.dp)).background(Code).padding(12.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        // Horizontally scrollable rather than wrapped: a command you cannot
        // read in full is a command you cannot check before running.
        Text(
            command,
            color = Color(0xFFD5DBE5),
            fontSize = 12.sp,
            fontFamily = FontFamily.Monospace,
            maxLines = 1,
            modifier = Modifier.horizontalScroll(rememberScrollState()),
        )
        Button(
            onClick = {
                val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(ClipData.newPlainText("Stream setup command", command))
                copied = true
            },
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
        ) {
            Text(if (copied) "Copied" else "Copy command")
        }
    }
}

@Composable
private fun Waiting(text: String) {
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp, color = Accent)
        Text(text, color = Dim, fontSize = 13.sp)
    }
}

@Composable
private fun SixDigitEntry(error: String?, onPair: (String) -> Unit) {
    var code by remember { mutableStateOf("") }
    Text("Type the six digits shown on the computer.", color = Dim, fontSize = 13.sp)
    OutlinedTextField(
        value = code,
        onValueChange = { v -> code = v.filter { it.isDigit() }.take(6) },
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
        textStyle = TextStyle(
            color = Color.White, fontSize = 26.sp, fontFamily = FontFamily.Monospace,
            letterSpacing = 8.sp, textAlign = TextAlign.Center,
        ),
        singleLine = true,
        modifier = Modifier.fillMaxWidth(),
    )
    if (error != null) Text(error, color = Bad, fontSize = 12.sp)
    Button(enabled = code.length == 6, onClick = { onPair(code) }, modifier = Modifier.fillMaxWidth()) { Text("Pair") }
}

/** `K7M29XQP4T` → `K7M2-9XQP-4T`, matching how the host prints it. */
private fun grouped(code: String): String =
    if (code.length == 10) "${code.take(4)}-${code.drop(4).take(4)}-${code.drop(8)}" else code
