package dev.corpeti.cast.discovery

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.util.Log
import dev.corpeti.cast.nativebridge.CorpetiNative
import dev.corpeti.cast.nativebridge.DiscoveredTv
import dev.corpeti.cast.service.MediaCastController
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors

/**
 * Discovers Miracast over Infrastructure (MS-MICE `_display._tcp.`) receivers on the local LAN
 * using both Android's native `NsdManager` and Corpeti's pure-Rust mDNS scanner in parallel.
 */
class TvDiscoveryManager(
    context: Context,
    private val scope: CoroutineScope,
) {
    companion object {
        private const val TAG = "TvDiscovery"
        private const val MICE_SERVICE_TYPE = "_display._tcp."
        private const val PREFS_NAME = "corpeti_tv_cache"
        private const val KEY_SAVED_TVS = "saved_tvs_v1"
        private const val MAX_SAVED_TVS = 8
    }

    private val appContext = context.applicationContext
    private val prefs = appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    private val nsdManager = appContext.getSystemService(Context.NSD_SERVICE) as NsdManager
    private val wifiManager = appContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
    private val resolveExecutor = Executors.newSingleThreadExecutor()

    private val foundByKey = ConcurrentHashMap<String, DiscoveredTv>()
    private val _devices = MutableStateFlow<List<DiscoveredTv>>(emptyList())
    val devices: StateFlow<List<DiscoveredTv>> = _devices.asStateFlow()

    private val _scanning = MutableStateFlow(false)
    val scanning: StateFlow<Boolean> = _scanning.asStateFlow()

    private var activeListener: NsdManager.DiscoveryListener? = null
    private var multicastLock: WifiManager.MulticastLock? = null
    private var scanJob: Job? = null

    init {
        loadSavedTvs()
    }

    fun startScan(durationMs: Long = 4500L) {
        stopScan()
        _scanning.value = true

        acquireMulticastLock()
        startNsdDiscovery()

        scanJob = scope.launch(Dispatchers.IO) {
            // Media players (DLNA/UPnP + Chromecast) for playing files, searched while the multicast lock is held.
            val mediaScan = launch { MediaCastController.scanRenderersBlocking(timeoutMs = 3000) }
            // Chromecast / Google TV displays for ultra-low-latency Cast Streaming (0F5096E8).
            val ccScan = launch {
                runCatching {
                    val found = CorpetiNative.scanChromecasts(timeoutMs = 2800)
                    for (tv in found) {
                        upsertDevice(tv)
                    }
                }.onFailure {
                    Log.w(TAG, "Chromecast mDNS scan failed: ${it.message}")
                }
            }
            // Run Rust MS-MICE mDNS fallback in parallel (handles routers where Android NsdManager misses records).
            runCatching {
                val rustFound = CorpetiNative.scanMice(timeoutMs = 2800)
                for (tv in rustFound) {
                    upsertDevice(tv)
                }
            }.onFailure {
                Log.w(TAG, "Rust mDNS scan failed: ${it.message}")
            }

            delay(durationMs.coerceAtLeast(1500L))
            ccScan.join()
            mediaScan.join()
            stopNsdDiscovery()
            releaseMulticastLock()
            _scanning.value = false
        }
    }

    fun stopScan() {
        scanJob?.cancel()
        scanJob = null
        stopNsdDiscovery()
        releaseMulticastLock()
        _scanning.value = false
    }

    fun addManualDevice(address: String): DiscoveredTv? {
        val trimmed = address.trim()
        if (trimmed.isEmpty()) return null
        val (host, port) = if (trimmed.contains(":")) {
            val parts = trimmed.split(":", limit = 2)
            parts[0].trim() to (parts[1].trim().toIntOrNull()?.coerceIn(1, 65535) ?: 7250)
        } else {
            trimmed to 7250
        }
        if (host.isEmpty()) return null
        val isCc = port == 8009
        val tv = DiscoveredTv(
            id = if (isCc) "chromecast:$host:$port" else "direct:$host:$port",
            name = if (isCc) "Chromecast ($host)" else "TV ($host)",
            ip = host,
            port = port,
            source = if (isCc) "Chromecast" else "Direct IP",
            protocol = if (isCc) "chromecast" else "miracast",
        )
        upsertDevice(tv)
        return tv
    }

    private fun upsertDevice(tv: DiscoveredTv, persist: Boolean = true) {
        val key = "${tv.ip}:${tv.port}"
        val existing = foundByKey[key]
        // Prefer live mDNS discovery & friendly names over generic "Saved" or "Direct IP" labels.
        val replace = existing == null ||
            existing.source == "Saved" ||
            existing.source == "Direct IP" ||
            (tv.source != "Saved" && tv.name.length >= existing.name.length)
        if (replace) {
            val mergedName = if (existing != null && tv.source == "Direct IP" && existing.name.length > tv.name.length) {
                existing.name
            } else {
                tv.name
            }
            foundByKey[key] = tv.copy(name = mergedName)
            _devices.value = foundByKey.values.sortedWith(
                compareBy<DiscoveredTv> { if (it.source == "Saved") 1 else 0 }
                    .thenBy { it.name.lowercase() }
            )
            if (persist) {
                saveTvs()
            }
        }
    }

    private fun loadSavedTvs() {
        val raw = prefs.getString(KEY_SAVED_TVS, null) ?: return
        runCatching {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val o = arr.getJSONObject(i)
                val ip = o.optString("ip", "")
                if (ip.isBlank()) continue
                val port = o.optInt("port", 7250).coerceIn(1, 65535)
                val protocol = o.optString("protocol", if (port == 8009) "chromecast" else "miracast")
                val name = o.optString("name", if (protocol == "chromecast") "Chromecast ($ip)" else "Miracast TV ($ip)")
                val id = o.optString("id", "saved:$ip:$port")
                upsertDevice(
                    DiscoveredTv(
                        id = id,
                        name = name,
                        ip = ip,
                        port = port,
                        source = "Saved",
                        protocol = protocol,
                    ),
                    persist = false,
                )
            }
        }
    }

    private fun saveTvs() {
        runCatching {
            val arr = JSONArray()
            foundByKey.values.take(MAX_SAVED_TVS).forEach { tv ->
                arr.put(
                    JSONObject().apply {
                        put("id", tv.id)
                        put("name", tv.name)
                        put("ip", tv.ip)
                        put("port", tv.port)
                        put("protocol", tv.protocol)
                    }
                )
            }
            prefs.edit().putString(KEY_SAVED_TVS, arr.toString()).apply()
        }
    }

    private fun startNsdDiscovery() {
        val listener = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(regType: String) {
                Log.d(TAG, "NSD discovery started for $regType")
            }

            override fun onServiceFound(serviceInfo: NsdServiceInfo) {
                resolveService(serviceInfo)
            }

            override fun onServiceLost(serviceInfo: NsdServiceInfo) {
                Log.d(TAG, "NSD service lost: ${serviceInfo.serviceName}")
            }

            override fun onDiscoveryStopped(serviceType: String) {
                Log.d(TAG, "NSD discovery stopped")
            }

            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                Log.w(TAG, "NSD start failed: $errorCode")
                stopNsdDiscovery()
            }

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {
                Log.w(TAG, "NSD stop failed: $errorCode")
            }
        }
        activeListener = listener
        runCatching {
            nsdManager.discoverServices(MICE_SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, listener)
        }.onFailure {
            Log.w(TAG, "discoverServices error: ${it.message}")
            activeListener = null
        }
    }

    private fun resolveService(serviceInfo: NsdServiceInfo) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            runCatching {
                nsdManager.registerServiceInfoCallback(
                    serviceInfo,
                    resolveExecutor,
                    object : NsdManager.ServiceInfoCallback {
                        override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) {}
                        override fun onServiceUpdated(info: NsdServiceInfo) {
                            val ipv4 = info.hostAddresses
                                .firstOrNull { it is Inet4Address && !it.isLoopbackAddress }
                                ?.hostAddress
                            if (!ipv4.isNullOrBlank()) {
                                val port = if (info.port > 0) info.port else 7250
                                upsertDevice(
                                    DiscoveredTv(
                                        id = "mice:$ipv4:$port",
                                        name = info.serviceName.ifBlank { "Miracast TV ($ipv4)" },
                                        ip = ipv4,
                                        port = port,
                                        source = "Wi-Fi",
                                    )
                                )
                            }
                            runCatching { nsdManager.unregisterServiceInfoCallback(this) }
                        }

                        override fun onServiceLost() {}
                        override fun onServiceInfoCallbackUnregistered() {}
                    }
                )
            }
        } else {
            @Suppress("DEPRECATION")
            runCatching {
                nsdManager.resolveService(
                    serviceInfo,
                    object : NsdManager.ResolveListener {
                        override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) {}
                        override fun onServiceResolved(info: NsdServiceInfo) {
                            val ipv4 = info.host?.takeIf { it is Inet4Address }?.hostAddress
                            if (!ipv4.isNullOrBlank()) {
                                val port = if (info.port > 0) info.port else 7250
                                upsertDevice(
                                    DiscoveredTv(
                                        id = "mice:$ipv4:$port",
                                        name = info.serviceName.ifBlank { "Miracast TV ($ipv4)" },
                                        ip = ipv4,
                                        port = port,
                                        source = "Wi-Fi",
                                    )
                                )
                            }
                        }
                    }
                )
            }
        }
    }

    private fun stopNsdDiscovery() {
        val listener = activeListener ?: return
        activeListener = null
        runCatching { nsdManager.stopServiceDiscovery(listener) }
    }

    private fun acquireMulticastLock() {
        runCatching {
            val lock = wifiManager.createMulticastLock("corpeti-cast-mdns")
            lock.setReferenceCounted(false)
            lock.acquire()
            multicastLock = lock
        }
    }

    private fun releaseMulticastLock() {
        runCatching {
            multicastLock?.takeIf { it.isHeld }?.release()
        }
        multicastLock = null
    }
}
