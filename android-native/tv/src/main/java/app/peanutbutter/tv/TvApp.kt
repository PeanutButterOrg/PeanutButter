package app.peanutbutter.tv

import android.app.ActivityManager
import android.app.Application
import android.content.Context
import android.content.Intent
import android.os.Handler
import android.os.Looper
import com.bumptech.glide.Glide
import com.bumptech.glide.GlideBuilder
import com.bumptech.glide.load.engine.cache.InternalCacheDiskCacheFactory
import com.bumptech.glide.load.engine.cache.LruResourceCache
import app.peanutbutter.core.ApiClient
import app.peanutbutter.core.AppExitCleanup
import app.peanutbutter.core.AppLog
import app.peanutbutter.core.AuthEvents
import app.peanutbutter.core.SessionStore
import app.peanutbutter.core.TorrentClient
import app.peanutbutter.tv.ui.PairingActivity
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import java.util.concurrent.Executors

class TvApp : Application() {
    lateinit var session: SessionStore
        private set
    lateinit var api: ApiClient
        private set

    @Volatile
    var activeStreamSession: String? = null

    /**
     * App-lifetime queue for small network writes that must outlive an Activity
     * (watch progress on pause / close). One thread keeps them in order and,
     * unlike runBlocking on the main thread, can't freeze the UI when the
     * server is slow or unreachable.
     */
    val backgroundWrites: CoroutineScope by lazy {
        CoroutineScope(
            SupervisorJob() + Executors.newSingleThreadExecutor { r ->
                Thread(r, "pb-bg-writes").apply { isDaemon = true }
            }.asCoroutineDispatcher(),
        )
    }

    private val writeLock = Any()
    private var lastWrite: Job? = null

    /**
     * Run server writes strictly one after another. The queue's single thread alone
     * doesn't do that: a write gives up the thread while it waits on the network.
     */
    fun enqueueWrite(write: suspend () -> Unit) {
        synchronized(writeLock) {
            val previous = lastWrite
            lastWrite = backgroundWrites.launch {
                previous?.join()
                runCatching { write() }
            }
        }
    }

    /** Wait for queued saves before reading progress back, but never for long. */
    suspend fun awaitWrites() {
        val pending = synchronized(writeLock) { lastWrite } ?: return
        withTimeoutOrNull(3_000L) { pending.join() }
    }

    private val mainHandler = Handler(Looper.getMainLooper())

    override fun onCreate() {
        super.onCreate()
        session = SessionStore(this)
        api = ApiClient(session)
        AuthEvents.setUnpairedListener {
            mainHandler.post { openPairingScreen() }
        }
        configureGlide()
        // Torrents run in :torrent via TorrentService so a native crash can't kill UI.
        AppLog.init(this)
        AppLog.i("TvApp", "onCreate")
        val prev = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { t, e ->
            AppLog.e("Crash", "uncaught in ${t.name}", e)
            prev?.uncaughtException(t, e)
        }
        upgradeLegacyPairing()
        AppExitCleanup.install(this, shouldWipe = { session.clearCacheOnExit }) { deleteFiles ->
            activeStreamSession = null
            runCatching { TorrentClient.stop(this, deleteFiles = deleteFiles) }
        }
    }

    /**
     * TVs paired before device keys existed stored the 6-digit code as their
     * token. Trade it for a key once; the server stops accepting bare codes
     * after a transition window. A rejected code is left to the normal 401
     * handling (it would fail as a token too).
     */
    private fun upgradeLegacyPairing() {
        val token = session.apiToken
        val base = session.serverUrl
        if (base.isBlank() || !token.matches(Regex("^\\d{6}$"))) return
        backgroundWrites.launch {
            runCatching {
                val r = api.exchangePairingCode(base, token)
                if (r is ApiClient.PairResult.Key && session.apiToken == token) {
                    session.apiToken = r.key
                }
            }.onFailure { AppLog.i("TvApp", "pairing upgrade skipped: ${it.message}") }
        }
    }

    private fun openPairingScreen() {
        val intent = Intent(this, PairingActivity::class.java)
            .addFlags(
                Intent.FLAG_ACTIVITY_NEW_TASK or
                    Intent.FLAG_ACTIVITY_CLEAR_TASK or
                    Intent.FLAG_ACTIVITY_CLEAR_TOP,
            )
        startActivity(intent)
    }

    /**
     * Picture memory: enough for a few screens of posters plus the hero art
     * (about 4 MB each). Glide's own figure (two screens) left room for a
     * couple of heroes, so posters were thrown out and decoded again on
     * every scroll. Glide still trims it when the system runs low.
     */
    private fun configureGlide() {
        val am = getSystemService(Context.ACTIVITY_SERVICE) as ActivityManager
        val lowRam = am.isLowRamDevice || am.memoryClass <= 128
        val memBytes = if (lowRam) {
            24L * 1024 * 1024
        } else {
            (am.memoryClass / 4L).coerceIn(40L, 72L) * 1024 * 1024
        }
        val diskBytes = if (lowRam) 64L * 1024 * 1024 else 160L * 1024 * 1024
        try {
            Glide.init(
                this,
                GlideBuilder()
                    .setMemoryCache(LruResourceCache(memBytes))
                    .setDiskCache(InternalCacheDiskCacheFactory(this, "pb_img", diskBytes)),
            )
        } catch (_: IllegalArgumentException) {
            // Already initialized — ignore
        }
    }
}

fun Application.asTv(): TvApp = this as TvApp
