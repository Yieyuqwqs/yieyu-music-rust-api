package com.yieyu.rustpanel

import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.net.Uri
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import kotlinx.coroutines.*
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent { Panel() }
    }
}

fun qrBitmap(text: String): Bitmap {
    val bits = QRCodeWriter().encode(text, BarcodeFormat.QR_CODE, 512, 512)
    val bmp = Bitmap.createBitmap(512, 512, Bitmap.Config.RGB_565)
    for (x in 0 until 512) for (y in 0 until 512)
        bmp.setPixel(x, y, if (bits[x, y]) android.graphics.Color.BLACK else android.graphics.Color.WHITE)
    return bmp
}

suspend fun call(base: String, path: String, key: String, method: String = "GET", body: String? = null): JSONObject =
    withContext(Dispatchers.IO) {
        runCatching {
            val c = URL(base.trimEnd('/') + path).openConnection() as HttpURLConnection
            c.requestMethod = method; c.connectTimeout = 8000; c.readTimeout = 60000
            c.setRequestProperty("x-yieyu-key", key)
            if (body != null) {
                c.doOutput = true; c.setRequestProperty("Content-Type", "application/json")
                c.outputStream.write(body.toByteArray())
            }
            val text = (if (c.responseCode < 400) c.inputStream else c.errorStream)
                ?.bufferedReader()?.readText() ?: "{}"
            JSONObject(text)
        }.getOrElse { JSONObject().put("ok", false).put("error", it.message ?: "连不上") }
    }

@Composable
fun Glass(title: String, content: @Composable ColumnScope.() -> Unit) {
    Card(
        shape = RoundedCornerShape(28.dp),
        colors = CardDefaults.cardColors(containerColor = Color.White.copy(alpha = 0.14f)),
        modifier = Modifier.fillMaxWidth().padding(vertical = 6.dp)
    ) {
        Column(Modifier.padding(18.dp)) {
            Text(title, color = Color.White, fontSize = 18.sp, fontWeight = FontWeight.Bold)
            Spacer(Modifier.height(10.dp)); content()
        }
    }
}

@Composable
fun Panel() {
    val ctx = LocalContext.current
    val prefs = remember { ctx.getSharedPreferences("panel", Context.MODE_PRIVATE) }
    var server by remember { mutableStateOf(prefs.getString("server", "http://47.93.170.110:18083") ?: "") }
    var key by remember { mutableStateOf(prefs.getString("key", "") ?: "") }
    var status by remember { mutableStateOf("还没刷新") }
    var platforms by remember { mutableStateOf("") }
    var keysText by remember { mutableStateOf("") }
    var logsText by remember { mutableStateOf("") }
    var selfText by remember { mutableStateOf("") }
    var newKeyName by remember { mutableStateOf("") }
    var claimQr by remember { mutableStateOf<String?>(null) }
    var confirm by remember { mutableStateOf<String?>(null) }
    var cookiePlatform by remember { mutableStateOf("netease") }
    var cookieText by remember { mutableStateOf("") }
    var cookieStatus by remember { mutableStateOf("") }
    val scope = rememberCoroutineScope()
    val controlBase = server.replace(":18083", ":18084")

    fun refresh() = scope.launch {
        prefs.edit().putString("server", server).putString("key", key).apply()
        val s = call(server, "/yieyu/v1/admin/status", key)
        status = if (s.optBoolean("ok"))
            "运行中 · 内存 ${s.optDouble("memory_mb")}MB · 今日解析 ${s.optInt("today_resolves")} · 成功率 ${(s.optDouble("success_rate") * 100).toInt()}%"
        else "连不上或主密钥不对"
        val arr = s.optJSONArray("platforms")
        platforms = if (arr == null) "" else (0 until arr.length()).joinToString("\n") {
            val o = arr.getJSONObject(it); "● ${o.optString("platform")}" + if (o.optBoolean("account")) "（已授权）" else ""
        }
        val ks = call(server, "/yieyu/v1/admin/keys", key).optJSONArray("keys")
        keysText = if (ks == null || ks.length() == 0) "暂无分发密钥" else (0 until ks.length()).joinToString("\n") {
            val o = ks.getJSONObject(it)
            "${o.optString("name")} · ${o.optInt("rate_per_minute")}/分 · 今日 ${o.optInt("used_today")}" +
                if (o.optBoolean("revoked")) " · 已吊销" else " · id=${o.optString("id")}"
        }
        val lg = call(server, "/yieyu/v1/admin/logs", key).optJSONArray("logs")
        logsText = if (lg == null || lg.length() == 0) "暂无日志" else (0 until minOf(lg.length(), 20)).joinToString("\n") {
            val o = lg.getJSONObject(it)
            "${o.optString("platform")} ${o.optString("quality")} ${if (o.optBoolean("ok")) "✓" else "✗"} ${o.optLong("ms")}ms ${o.optLong("bytes")}B"
        }
    }
    LaunchedEffect(Unit) { if (key.isNotEmpty()) refresh() }

    Box(Modifier.fillMaxSize().background(Brush.verticalGradient(listOf(Color(0xFF0B1E4B), Color(0xFF123B7A), Color(0xFF0A2A5E))))) {
        Column(Modifier.fillMaxSize().padding(16.dp).verticalScroll(rememberScrollState())) {
            Text("夜雨 Rust API", color = Color.White, fontSize = 28.sp, fontWeight = FontWeight.Bold)
            Text("控制面板 · 直连北京服务器", color = Color.White.copy(alpha = 0.7f))
            Spacer(Modifier.height(12.dp))
            Glass("连接") {
                OutlinedTextField(server, { server = it }, label = { Text("服务器地址") }, modifier = Modifier.fillMaxWidth())
                OutlinedTextField(key, { key = it }, label = { Text("主密钥") }, modifier = Modifier.fillMaxWidth())
                Button(onClick = { refresh() }, modifier = Modifier.fillMaxWidth()) { Text("刷新状态") }
            }
            Glass("服务状态") { Text(status, color = Color.White) }
            Glass("服务控制") {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(onClick = { scope.launch { call(controlBase, "/yieyu/v1/control/start", key, "POST", "{}"); refresh() } }) { Text("启动") }
                    Button(onClick = { confirm = "stop" }, colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFB3261E))) { Text("关闭") }
                    Button(onClick = { confirm = "restart" }) { Text("重启") }
                }
            }
            Glass("六平台") { Text(platforms.ifEmpty { "刷新后显示" }, color = Color.White) }
            Glass("账号Cookie") {
                Text("只填自己账号的cookie 服务端600文件保存 不回显", color = Color.White.copy(alpha = 0.7f))
                listOf(listOf("netease" to "网易云", "kuwo" to "酷我", "kugou" to "酷狗"),
                       listOf("migu" to "咪咕", "bilibili" to "B站", "qq" to "QQ")).forEach { row ->
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        row.forEach { (id, label) ->
                            Button(onClick = { cookiePlatform = id },
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (cookiePlatform == id) Color(0xFF2E7D32) else Color.White.copy(alpha = 0.25f))
                            ) { Text(label) }
                        }
                    }
                }
                OutlinedTextField(cookieText, { cookieText = it }, label = { Text("$cookiePlatform cookie") },
                    visualTransformation = PasswordVisualTransformation(), modifier = Modifier.fillMaxWidth())
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(onClick = {
                        scope.launch {
                            val r = call(server, "/yieyu/v1/admin/cookies", key, "POST",
                                JSONObject().put("platform", cookiePlatform).put("cookie", cookieText.trim()).toString())
                            cookieStatus = if (r.optBoolean("ok")) "$cookiePlatform 已保存" else "保存失败 主密钥或平台不对"
                            cookieText = ""; refresh()
                        }
                    }) { Text("保存Cookie") }
                    Button(onClick = {
                        scope.launch {
                            val r = call(server, "/yieyu/v1/admin/cookies", key, "POST",
                                JSONObject().put("platform", cookiePlatform).put("cookie", "").toString())
                            cookieStatus = if (r.optBoolean("ok")) "$cookiePlatform 已清除" else "清除失败"
                            cookieText = ""; refresh()
                        }
                    }, colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFB3261E))) { Text("清除") }
                }
                if (cookieStatus.isNotEmpty()) Text(cookieStatus, color = Color.White)
            }
            Glass("密钥分发") {
                Text(keysText, color = Color.White)
                OutlinedTextField(newKeyName, { newKeyName = it }, label = { Text("新密钥名称") }, modifier = Modifier.fillMaxWidth())
                Button(onClick = {
                    scope.launch {
                        val r = call(server, "/yieyu/v1/admin/keys", key, "POST",
                            JSONObject().put("name", newKeyName.ifEmpty { "未命名" }).put("rate_per_minute", 30).put("expires_days", 30).toString())
                        claimQr = r.optString("claim_qr").ifEmpty { null }
                        refresh()
                    }
                }, modifier = Modifier.fillMaxWidth()) { Text("发放密钥（扫码领取）") }
                claimQr?.let {
                    Spacer(Modifier.height(8.dp))
                    Image(qrBitmap(it).asImageBitmap(), contentDescription = "领取二维码", modifier = Modifier.size(220.dp))
                    Text("扫码领取，只显示一次", color = Color.White.copy(alpha = 0.7f))
                }
            }
            Glass("真字节自测") {
                Button(onClick = {
                    scope.launch {
                        selfText = "自测中…"
                        val r = call(server, "/yieyu/v1/admin/selftest", key, "POST", "{}").optJSONArray("results")
                        selfText = if (r == null) "自测失败" else (0 until r.length()).joinToString("\n") {
                            val o = r.getJSONObject(it)
                            "${o.optString("platform")} ${if (o.optBoolean("ok")) "✓" else "✗"} ${o.optLong("bytes")}B 拉${o.optInt("pulled")}B ${o.optLong("ms")}ms"
                        }
                    }
                }, modifier = Modifier.fillMaxWidth()) { Text("六平台自测") }
                if (selfText.isNotEmpty()) Text(selfText, color = Color.White)
            }
            Glass("日志") { Text(logsText, color = Color.White) }
        }
    }
    confirm?.let { action ->
        AlertDialog(
            onDismissRequest = { confirm = null },
            title = { Text(if (action == "stop") "确认关闭？" else "确认重启？") },
            text = { Text(if (action == "stop") "关闭后解析全停，面板启动按钮可再开。" else "重启期间解析短暂中断。") },
            confirmButton = {
                Button(onClick = {
                    confirm = null
                    scope.launch { call(controlBase, "/yieyu/v1/control/$action", key, "POST", "{\"confirm\":true}"); refresh() }
                }) { Text(if (action == "stop") "确认关闭" else "确认重启") }
            },
            dismissButton = { Button(onClick = { confirm = null }) { Text("取消") } }
        )
    }
}
