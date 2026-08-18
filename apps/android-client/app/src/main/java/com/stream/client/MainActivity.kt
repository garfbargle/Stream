package com.stream.client

import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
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
    val pairing by app.pairingResult.collectAsState()
    val sessionReady by app.sessionReady.collectAsState()
    var showPairing by remember { mutableStateOf(false) }
    val posture = remember { PostureDetector.detect(app) }

    LaunchedEffect(sessionReady) {
        sessionReady?.let {
            app.sessionReady.value = null
            onConnect(it)
        }
    }
    LaunchedEffect(pairing) {
        if (pairing?.first == true) showPairing = false
    }

    Surface(Modifier.fillMaxSize(), color = Bg) {
        Column(Modifier.fillMaxSize().padding(horizontal = if (posture == Posture.Phone) 16.dp else 28.dp)) {
            Row(
                Modifier.fillMaxWidth().padding(vertical = 18.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Stream", color = Color.White, fontSize = 17.sp, style = MaterialTheme.typography.titleMedium)
                Spacer(Modifier.weight(1f))
                Button(onClick = { app.pairingResult.value = null; showPairing = true }) {
                    Text("Add computer")
                }
            }
            if (computers.none { it.paired }) {
                Column(
                    Modifier.fillMaxSize().weight(1f),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.Center,
                ) {
                    Text("No computers yet", color = Color.White, fontSize = 16.sp)
                    Spacer(Modifier.height(6.dp))
                    Text(
                        "Install the Stream Host on a computer, then tap\n“Add computer” and enter the six-digit code it shows.",
                        color = Dim, fontSize = 13.sp, textAlign = TextAlign.Center,
                    )
                }
            } else {
                LazyVerticalGrid(
                    columns = GridCells.Adaptive(minSize = if (posture == Posture.Phone) 300.dp else 260.dp),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                    modifier = Modifier.weight(1f),
                ) {
                    items(computers.filter { it.paired }, key = { it.deviceId }) { c ->
                        ComputerCard(c, onConnect = { onConnect(c.deviceId) }, onForget = { app.core.forget(c.deviceId) }, connectFirst = { app.core.connect(c.deviceId, 2560u, 1600u) })
                    }
                }
            }
        }
    }

    if (showPairing) {
        PairDialog(
            error = pairing?.takeIf { !it.first }?.second,
            onDismiss = { showPairing = false },
            onPair = { code -> app.core.pair(code) },
        )
    }
}

@Composable
private fun ComputerCard(c: Computer, onConnect: () -> Unit, onForget: () -> Unit, connectFirst: () -> Unit) {
    Card(
        colors = CardDefaults.cardColors(containerColor = Panel),
        border = androidx.compose.foundation.BorderStroke(1.dp, PanelBorder),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(c.name, color = Color.White, fontSize = 15.sp, modifier = Modifier.weight(1f), maxLines = 1)
                Text(
                    if (c.online) "online" else "offline",
                    color = if (c.online) Ok else Dim,
                    fontSize = 11.sp,
                )
            }
            Text(c.platform, color = Dim, fontSize = 12.sp)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(
                    onClick = connectFirst,
                    enabled = c.online,
                    modifier = Modifier.weight(1f),
                    contentPadding = PaddingValues(vertical = 8.dp),
                ) { Text("Connect") }
                OutlinedButton(onClick = onForget, contentPadding = PaddingValues(horizontal = 14.dp, vertical = 8.dp)) {
                    Text("Forget", color = Dim)
                }
            }
        }
    }
}

@Composable
private fun PairDialog(error: String?, onDismiss: () -> Unit, onPair: (String) -> Unit) {
    var code by remember { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = Panel,
        title = { Text("Add computer", color = Color.White) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text("Type the six digits shown on the computer.", color = Dim, fontSize = 13.sp)
                OutlinedTextField(
                    value = code,
                    onValueChange = { v -> code = v.filter { it.isDigit() }.take(6) },
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                    textStyle = androidx.compose.ui.text.TextStyle(
                        color = Color.White, fontSize = 26.sp, fontFamily = FontFamily.Monospace,
                        letterSpacing = 8.sp, textAlign = TextAlign.Center,
                    ),
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                if (error != null) Text(error, color = Color(0xFFE5484D), fontSize = 12.sp)
            }
        },
        confirmButton = {
            Button(enabled = code.length == 6, onClick = { onPair(code) }) { Text("Pair") }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel", color = Dim) } },
    )
}
