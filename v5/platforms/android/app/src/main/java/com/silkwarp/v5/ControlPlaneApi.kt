package com.silkwarp.v5

import org.json.JSONObject
import java.io.BufferedReader
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.net.URLEncoder

data class AndroidControlPlaneSession(
    val apiUrl: String,
    val token: String,
    val displayName: String,
    val relayCsv: String,
    val networkSecret: String,
)

data class AndroidDeviceItem(
    val id: String,
    val name: String,
    val os: String,
    val meshIp: String,
    val online: Boolean,
)

/**
 * Zero-dependency Android Control Plane client supporting public-internet login,
 * automatic `sw-relay` (:19851) discovery, and live online device listing.
 */
object ControlPlaneApi {
    fun login(apiUrl: String, username: String, password: String, deviceId: String): AndroidControlPlaneSession {
        val base = apiUrl.trim().trimEnd('/')
        val body = JSONObject().apply {
            put("username", username.trim())
            put("password", password)
            put("device_id", deviceId)
        }
        val loginRes = requestJson("$base/api/auth/login", "POST", null, body.toString())
        val token = loginRes.optString("token", "")
        if (token.isEmpty()) {
            throw IllegalStateException(loginRes.optString("error", "登录失败"))
        }
        val userObj = loginRes.optJSONObject("user")
        val displayName = userObj?.optString("display_name", username) ?: username

        val bsUrl = "$base/api/bootstrap/config?device_id=${URLEncoder.encode(deviceId, "UTF-8")}&name=SilkWarp-Android&os=android"
        val bs = requestJson(bsUrl, "GET", token, null)
        val et = bs.optJSONObject("easytier")
        val secret = et?.optString("network_secret", "") ?: ""
        val relays = LinkedHashSet<String>()
        val peers = et?.optJSONArray("peers")
        if (peers != null) {
            for (i in 0 until peers.length()) {
                val raw = peers.optString(i, "")
                runCatching {
                    val h = URI(raw).host
                    if (!h.isNullOrBlank()) relays.add("$h:19851")
                }
            }
        }
        runCatching {
            val h = URI(base).host
            if (!h.isNullOrBlank()) relays.add("$h:19851")
        }

        return AndroidControlPlaneSession(
            apiUrl = base,
            token = token,
            displayName = displayName,
            relayCsv = relays.joinToString(","),
            networkSecret = secret,
        )
    }

    fun fetchDevices(session: AndroidControlPlaneSession): List<AndroidDeviceItem> {
        val res = requestJson("${session.apiUrl}/api/devices", "GET", session.token, null)
        val arr = res.optJSONArray("devices") ?: return emptyList()
        val out = mutableListOf<AndroidDeviceItem>()
        for (i in 0 until arr.length()) {
            val d = arr.optJSONObject(i) ?: continue
            out.add(
                AndroidDeviceItem(
                    id = d.optString("id", ""),
                    name = d.optString("name", "Node"),
                    os = d.optString("os", "windows"),
                    meshIp = d.optString("mesh_ip", ""),
                    online = d.optBoolean("online", false),
                )
            )
        }
        return out.sortedWith(compareByDescending<AndroidDeviceItem> { it.online }.thenBy { it.name })
    }

    private fun requestJson(urlStr: String, method: String, token: String?, payload: String?): JSONObject {
        val conn = (URL(urlStr).openConnection() as HttpURLConnection).apply {
            requestMethod = method
            connectTimeout = 8_000
            readTimeout = 8_000
            setRequestProperty("Accept", "application/json")
            if (!token.isNullOrEmpty()) {
                setRequestProperty("Authorization", "Bearer $token")
            }
            if (payload != null) {
                doOutput = true
                setRequestProperty("Content-Type", "application/json; charset=utf-8")
            }
        }
        try {
            if (payload != null) {
                OutputStreamWriter(conn.outputStream, Charsets.UTF_8).use { it.write(payload) }
            }
            val code = conn.responseCode
            val stream = if (code in 200..299) conn.inputStream else conn.errorStream
            val text = stream?.use { BufferedReader(InputStreamReader(it, Charsets.UTF_8)).readText() } ?: "{}"
            val json = runCatching { JSONObject(text) }.getOrDefault(JSONObject())
            if (code !in 200..299) {
                throw IllegalStateException(json.optString("error", "HTTP $code"))
            }
            return json
        } finally {
            conn.disconnect()
        }
    }
}
