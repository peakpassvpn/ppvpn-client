package com.peakpassvpn.ppvpn

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.util.Log
import com.peakpassvpn.ppvpn.tunnel.TunnelHost
import java.io.File
import java.nio.file.Files
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import org.json.JSONArray
import org.json.JSONObject

// The system VPN (#448), in its own process (:tunnel, ci-build.sh's
// manifest entry): started and stopped by VpnPlugin, its state broadcast
// within the package for the app's process.
//
// On start: the TUN as the tunnel host's settings say (docs/mobile.md), the
// network pushed to the host (the first one before it starts, as on iOS),
// then the host on the TUN's fd, serving tunnel.sock in filesDir/data
// (Flutter's ClientConfig.data_dir), which the app's client connects to
// (crates/desktop tunnel.rs). "on" once it serves.
// The host's own sockets leave outside the tunnel through protect. A start
// from the system (always-on, no action) is not served yet.
//
// The host's calls block (stop waits for the engine): they and every change
// of state run on one worker thread, in order, so a stop right after a
// start finds it started and a start right after a stop starts again. A
// stop ends the service only if no start came after it (stopSelfResult).
//
// IPv4 and IPv6 both enter the TUN (ipv6_address, ipv6_routes; #511), so
// an app's IPv6 on a dual-stack network does not go around it. The
// network's addresses go to the host with its IPv6 ones: a global one
// tells the engine the network reaches the IPv6 internet.
class TunnelService : VpnService() {
    // Written on the worker only; read by publish from any thread.
    @Volatile private var state = STATE_OFF
    /** The last start's id, for a stop from the host or the system. */
    @Volatile private var lastStartId = 0
    private val worker = Executors.newSingleThreadExecutor()
    private var tun: ParcelFileDescriptor? = null
    private var network: NetworkWatch? = null
    // Worker-owned. A queued native exit must not stop a newer tunnel.
    private var generation = 0L
    // Worker-owned. Tracks whether TunnelHost is currently in Doze sleep.
    private var deviceIdle = false

    private val query = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) = publish()
    }

    private val idle = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action != PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED) return
            val sleeping = getSystemService(PowerManager::class.java)?.isDeviceIdleMode == true
            run {
                if (state == STATE_ON && sleeping != deviceIdle) {
                    deviceIdle = sleeping
                    if (sleeping) TunnelHost.sleep() else TunnelHost.wake()
                }
            }
        }
    }

    override fun onCreate() {
        super.onCreate()
        val filter = IntentFilter(ACTION_QUERY)
        val idleFilter = IntentFilter(PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(query, filter, Context.RECEIVER_NOT_EXPORTED)
            registerReceiver(idle, idleFilter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            registerReceiver(query, filter)
            registerReceiver(idle, idleFilter)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        lastStartId = startId
        when (intent?.action) {
            ACTION_START -> {
                promoteForeground()
                run(::start)
            }
            ACTION_STOP -> stop(startId)
            else -> run { if (state == STATE_OFF) stopSelfResult(startId) }
        }
        return START_NOT_STICKY
    }

    /** Another VPN app took over, or the user revoked the permission. */
    override fun onRevoke() = stop(lastStartId)

    override fun onDestroy() {
        unregisterReceiver(query)
        unregisterReceiver(idle)
        // Destroyed without a stop first (by the system): the host still
        // goes down before the process may.
        run(::shutDown)
        worker.shutdown()
        worker.awaitTermination(SHUTDOWN_WAIT_S, TimeUnit.SECONDS)
        set(STATE_OFF)
        stopForeground(STOP_FOREGROUND_REMOVE)
        super.onDestroy()
    }

    private fun promoteForeground() {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(VPN_CHANNEL, "VPN connection", NotificationManager.IMPORTANCE_LOW),
        )
        val icon = resources.getIdentifier("ic_notification", "drawable", packageName)
            .takeIf { it != 0 } ?: android.R.drawable.ic_lock_lock
        val builder = Notification.Builder(this, VPN_CHANNEL)
            .setSmallIcon(icon)
            .setContentTitle(SESSION)
            .setContentText("VPN is running")
            .setOngoing(true)
            .setCategory(Notification.CATEGORY_SERVICE)
        packageManager.getLaunchIntentForPackage(packageName)?.let { launch ->
            builder.setContentIntent(
                PendingIntent.getActivity(this, 0, launch, PendingIntent.FLAG_IMMUTABLE),
            )
        }
        val notification = builder.build()
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(
                VPN_NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED,
            )
        } else {
            startForeground(VPN_NOTIFICATION_ID, notification)
        }
    }

    /** On the worker; nothing once the service is destroyed (a late onExit). */
    private fun run(task: () -> Unit) {
        try {
            worker.execute(task)
        } catch (e: RejectedExecutionException) {
            Log.w(TAG, "the service is gone: $e")
        }
    }

    /** On the worker. */
    private fun start() {
        if (state != STATE_OFF) {
            publish()
            return
        }
        generation += 1
        deviceIdle = false
        set(STATE_CONNECTING)
        val failure = try {
            open()
        } catch (e: Exception) {
            error(e.toString())
        }
        if (failure == null) {
            Log.i(TAG, "tunnel started")
            set(STATE_ON)
            return
        }
        Log.e(TAG, "start: $failure")
        shutDown()
        set(STATE_OFF)
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelfResult(lastStartId)
    }

    /** The TUN, the network, the host: null once the host serves, else its error as JSON. */
    private fun open(): String? {
        val settings = JSONObject(TunnelHost.settings() ?: return error("no tun settings"))
        val socket = socketFile()
        val builder = Builder().setSession(SESSION).setMtu(settings.getInt("mtu"))
        try {
            // Exclude our own app UID so control-plane and write-only telemetry
            // requests from the UI process always exit over the physical network
            // and never loop into our own VPN tunnel (#1083).
            builder.addDisallowedApplication(packageName)
        } catch (e: android.content.pm.PackageManager.NameNotFoundException) {
            Log.w(TAG, "addDisallowedApplication($packageName): $e")
        }
        cidr(settings.getString("ipv4_address")).let { (address, prefix) -> builder.addAddress(address, prefix) }
        for (route in settings.getJSONArray("ipv4_routes").strings()) {
            cidr(route).let { (address, prefix) -> builder.addRoute(address, prefix) }
        }
        settings.optString("ipv6_address").takeIf { it.isNotEmpty() }?.let {
            cidr(it).let { (address, prefix) -> builder.addAddress(address, prefix) }
        }
        for (route in settings.optJSONArray("ipv6_routes")?.strings().orEmpty()) {
            cidr(route).let { (address, prefix) -> builder.addRoute(address, prefix) }
        }
        settings.getJSONArray("dns_servers").strings().forEach { builder.addDnsServer(it) }
        val fd = builder.establish() ?: return error("the VPN is not allowed (establish)")
        return startHost(fd, socket)
    }

    /**
     * The Flutter bridge puts ClientConfig.data_dir under APP_DIR/data;
     * TunnelTransport::in_dir connects to tunnel.sock inside that directory.
     * Create it here too so a system-started service can start first.
     */
    private fun socketFile(): File =
        Files.createDirectories(File(filesDir, DATA_DIR).toPath()).resolve(SOCKET_FILE).toFile()

    private fun startHost(fd: ParcelFileDescriptor, socket: File): String? {
        tun = fd
        network = NetworkWatch(this) { current, netState ->
            // The tunnel is metered as its network is.
            setUnderlyingNetworks(current?.let { arrayOf(it) })
            TunnelHost.networkChanged(netState)?.let { Log.e(TAG, "network: $it") }
        }.also { it.start(waitForFirst = true) }
        return TunnelHost.start(
            fd.fd,
            socket.path,
            File(filesDir, STATE_DIR).path,
            null,
            listener(generation),
        )
    }

    private fun listener(hostGeneration: Long) = object : TunnelHost.Listener {
        override fun protect(fd: Int): Boolean = this@TunnelService.protect(fd)

        override fun onExit(reason: String) {
            Log.e(TAG, "host exit: $reason")
            stop(lastStartId, hostGeneration)
        }

        override fun onBlockNotice(noticeJson: String) {
            postBlockNoticeNotification(noticeJson)
        }
    }

    private fun postBlockNoticeNotification(noticeJson: String) {
        val obj = try {
            JSONObject(noticeJson)
        } catch (_: Exception) {
            return
        }
        val domain = obj.optString("domain").trim()
        if (domain.isEmpty()) return
        val (title, body) = localizedNoticeCopy(obj)
        if (title.isEmpty() && body.isEmpty()) return

        val manager = getSystemService(NotificationManager::class.java) ?: return
        manager.createNotificationChannel(
            NotificationChannel(NOTICE_CHANNEL, "Policy notices", NotificationManager.IMPORTANCE_DEFAULT),
        )
        if (!manager.areNotificationsEnabled() ||
            manager.getNotificationChannel(NOTICE_CHANNEL)?.importance == NotificationManager.IMPORTANCE_NONE
        ) {
            return
        }
        val icon = resources.getIdentifier("ic_notification", "drawable", packageName)
            .takeIf { it != 0 } ?: android.R.drawable.ic_dialog_info
        val builder = Notification.Builder(this, NOTICE_CHANNEL)
            .setSmallIcon(icon)
            .setContentTitle(title.ifEmpty { SESSION })
            .setContentText(body)
            .setStyle(Notification.BigTextStyle().bigText(body))
            .setAutoCancel(true)
            .setOnlyAlertOnce(true)
        packageManager.getLaunchIntentForPackage(packageName)?.let { launch ->
            launch.addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            builder.setContentIntent(
                PendingIntent.getActivity(
                    this,
                    domain.hashCode(),
                    launch,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                ),
            )
        }
        try {
            manager.notify("ppvpn-block-$domain", BLOCK_NOTICE_NOTIFICATION_ID, builder.build())
        } catch (_: SecurityException) {
        }
    }

    private fun localizedNoticeCopy(obj: JSONObject): Pair<String, String> {
        val explicitTitle = obj.optString("title")
        val explicitBody = obj.optString("message")
        if (!obj.isNull("title") && !obj.isNull("message") &&
            (explicitTitle.isNotEmpty() || explicitBody.isNotEmpty())
        ) {
            return explicitTitle to explicitBody
        }
        val tag = java.util.Locale.getDefault().toLanguageTag().lowercase()
        val isZh = tag.startsWith("zh")
        val isHant = tag.contains("hant") || tag.endsWith("-tw") || tag.endsWith("-hk") || tag.endsWith("-mo")
        fun pick(hant: String, cn: String, en: String): String {
            if (isZh) {
                if (isHant) return hant.ifEmpty { cn.ifEmpty { en } }
                return cn.ifEmpty { hant.ifEmpty { en } }
            }
            return en.ifEmpty { cn.ifEmpty { hant } }
        }
        val title = pick(
            obj.optString("title_zh_hant"),
            obj.optString("title_zh_cn"),
            obj.optString("title_en"),
        )
        val body = pick(
            obj.optString("message_zh_hant"),
            obj.optString("message_zh_cn"),
            obj.optString("message_en"),
        )
        return title to body
    }

    /** Ends the service unless a start newer than [startId] came. */
    private fun stop(startId: Int, hostGeneration: Long? = null) = run {
        if (hostGeneration != null && hostGeneration != generation) return@run
        if (state != STATE_OFF) {
            set(STATE_DISCONNECTING)
            shutDown()
            set(STATE_OFF)
        }
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelfResult(startId)
    }

    /**
     * On the worker: no more networks, the host (which blocks until done),
     * then the TUN. A network change the callback's thread is pushing in
     * the meantime only records the network for the next start: the host
     * is taken out before it stops.
     */
    private fun shutDown() {
        generation += 1
        deviceIdle = false
        network?.stop()
        network = null
        TunnelHost.stop()
        tun?.close()
        tun = null
    }

    private fun set(next: String) {
        state = next
        publish()
    }

    private fun publish() {
        sendBroadcast(Intent(ACTION_STATE).setPackage(packageName).putExtra(EXTRA_STATE, state))
    }

    companion object {
        const val ACTION_START = "com.peakpassvpn.ppvpn.vpn.START"
        const val ACTION_STOP = "com.peakpassvpn.ppvpn.vpn.STOP"
        const val ACTION_STATE = "com.peakpassvpn.ppvpn.vpn.STATE"
        const val ACTION_QUERY = "com.peakpassvpn.ppvpn.vpn.QUERY"
        const val EXTRA_STATE = "state"
        const val STATE_OFF = "off"
        const val STATE_CONNECTING = "connecting"
        const val STATE_ON = "on"
        const val STATE_DISCONNECTING = "disconnecting"

        /** The VPN's name in the system's settings and notification. */
        private const val SESSION = "PPVPN"
        private const val VPN_CHANNEL = "ppvpn-vpn"
        private const val NOTICE_CHANNEL = "ppvpn-notices"
        private const val VPN_NOTIFICATION_ID = 1
        private const val BLOCK_NOTICE_NOTIFICATION_ID = 3
        /** Matches apps/flutter/rust/src/dirs.rs (`ClientConfig.data_dir`). */
        private const val DATA_DIR = "data"
        /** In `filesDir/data`, where the app's client connects (crates/desktop tunnel.rs SOCKET_FILE). */
        private const val SOCKET_FILE = "tunnel.sock"
        private const val STATE_DIR = "tunnel-state"
        private const val SHUTDOWN_WAIT_S = 10L

        fun intent(context: Context, action: String): Intent =
            Intent(context, TunnelService::class.java).setAction(action)

        /** An error as the host's JSON. */
        private fun error(message: String): String =
            JSONObject().put("code", "TUNNEL_INTERNAL").put("message", message).toString()

        /** "10.60.159.89/30" as its address and prefix length. */
        private fun cidr(text: String): Pair<String, Int> {
            val slash = text.indexOf('/')
            require(slash > 0) { "not a CIDR: $text" }
            return text.substring(0, slash) to text.substring(slash + 1).toInt()
        }

        private fun JSONArray.strings(): List<String> = (0 until length()).map(::getString)
    }
}

private const val TAG = "PPVPN"

/**
 * The network outside the tunnel, pushed to the host as the engine's
 * NetworkState JSON (docs/host-integration.md section 11): the best network
 * that is not a VPN, its interface, type, addresses and gateway; `{}` when
 * there is none. Each change once. [start] returns once the first is in
 * (offline if none comes within a moment), so the host starts with it.
 */
internal class NetworkWatch(
    context: Context,
    private val onChanged: (Network?, String) -> Unit,
) {
    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private val thread = HandlerThread("ppvpn-network").apply { start() }
    private val handler = Handler(thread.looper)
    private val first = CountDownLatch(1)

    // On the handler's thread.
    private var current: Network? = null
    private var capabilities: NetworkCapabilities? = null
    private var links: LinkProperties? = null
    private var sent: String? = null
    @Volatile private var stopped = false

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            if (network != current) {
                current = network
                capabilities = connectivity.getNetworkCapabilities(network)
                links = connectivity.getLinkProperties(network)
            }
            push()
        }

        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            if (network != current) return
            capabilities = caps
            push()
        }

        override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) {
            if (network != current) return
            links = properties
            push()
        }

        override fun onLost(network: Network) {
            if (network != current) return
            current = null
            capabilities = null
            links = null
            push()
        }
    }

    fun start(waitForFirst: Boolean = true) {
        val request = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            connectivity.registerBestMatchingNetworkCallback(request, callback, handler)
        } else {
            connectivity.requestNetwork(request, callback, handler)
        }
        if (waitForFirst) {
            if (!first.await(FIRST_WAIT_MS, TimeUnit.MILLISECONDS)) {
                handler.post { push() }
                first.await()
            }
        } else {
            handler.postDelayed({ if (!stopped && sent == null) push() }, FIRST_WAIT_MS)
        }
    }

    fun stop() {
        stopped = true
        try {
            connectivity.unregisterNetworkCallback(callback)
        } catch (e: IllegalArgumentException) {
            // Never registered.
        }
        handler.removeCallbacksAndMessages(null)
        thread.quitSafely()
    }

    private fun push() {
        if (stopped) {
            first.countDown()
            return
        }
        val state = json()
        if (state != sent) {
            sent = state
            onChanged(current, state)
        }
        first.countDown()
    }

    private fun json(): String {
        val links = links ?: return "{}"
        val caps = capabilities ?: return "{}"
        val name = links.interfaceName ?: return "{}"
        val type = when {
            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
            else -> "other"
        }
        val addresses = JSONArray()
        for (link in links.linkAddresses) {
            val host = link.address.hostAddress?.substringBefore('%') ?: continue
            addresses.put("$host/${link.prefixLength}")
        }
        val gateway = links.routes
            .firstOrNull { it.isDefaultRoute && it.gateway?.isAnyLocalAddress == false }
            ?.gateway?.hostAddress?.substringBefore('%')
        return JSONObject()
            .put("interface", name)
            .put("type", type)
            .put("addresses", addresses)
            .apply { if (gateway != null) put("gateway", gateway) }
            .put("expensive", !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED))
            .put(
                "constrained",
                connectivity.restrictBackgroundStatus == ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED,
            )
            .toString()
    }

    private companion object {
        const val FIRST_WAIT_MS = 2000L
    }
}
