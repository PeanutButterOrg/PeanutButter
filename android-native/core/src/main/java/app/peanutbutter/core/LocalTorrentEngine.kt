package app.peanutbutter.core

import android.content.Context
import android.util.Log
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.libtorrent4j.AlertListener
import org.libtorrent4j.AnnounceEntry
import org.libtorrent4j.Priority
import org.libtorrent4j.SessionManager
import org.libtorrent4j.SettingsPack
import org.libtorrent4j.swig.settings_pack
import org.libtorrent4j.TorrentHandle
import org.libtorrent4j.TorrentInfo
import org.libtorrent4j.TorrentStatus
import org.libtorrent4j.alerts.AddTorrentAlert
import org.libtorrent4j.alerts.Alert
import org.libtorrent4j.alerts.AlertType
import org.libtorrent4j.alerts.MetadataReceivedAlert
import org.libtorrent4j.alerts.TorrentRemovedAlert
import org.libtorrent4j.LibTorrent
import org.libtorrent4j.Sha1Hash
import org.libtorrent4j.TorrentFlags
import org.libtorrent4j.swig.session_handle
import org.libtorrent4j.swig.torrent_flags_t
import java.io.File
import java.net.URLEncoder
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * On-device libtorrent streaming (Flutter LocalTorrentEngine parity).
 * Server only supplies magnets — pieces never land on Zima.
 */
object LocalTorrentEngine {
    private const val TAG = "LocalTorrent"
    /** Seconds of video kept downloading ahead of the player's read position. */
    internal const val READAHEAD_SECONDS = 90.0
    /** Pieces given an immediate deadline while little is ready. */
    private const val RUSH = 17
    private const val MAX_MAGNET_TRACKERS = 20
    private const val START_BYTES = 4L * 1024 * 1024
    private const val RESUME_BACK_BYTES = 8L * 1024 * 1024
    /**
     * libtorrent's 32-bit Android build downloads, checks and writes on a
     * single thread (64-bit has separate disk threads), so it gets fewer
     * peers and less uploading to look after.
     */
    private val singleThreaded = !android.os.Process.is64Bit()
    private val maxPeers = if (singleThreaded) 80 else 200
    /** Unlimited uploading filled slow uplinks, which holds downloads back. */
    private val uploadLimit = (if (singleThreaded) 256 else 512) * 1024
    /** Fallback when the server hasn't sent its live list (serverInfo.streamTrackers). */
    private val publicTrackers = listOf(
        "udp://tracker.opentrackr.org:1337/announce",
        "udp://open.demonii.com:1337/announce",
        "udp://open.stealth.si:80/announce",
        "udp://tracker.torrent.eu.org:451/announce",
        "udp://exodus.desync.com:6969/announce",
        "udp://explodie.org:6969/announce",
        "udp://tracker.theoks.net:6969/announce",
        "udp://tracker.dler.org:6969/announce",
        "udp://bt1.archive.org:6969/announce",
        "udp://bt2.archive.org:6969/announce",
        "http://tracker.opentrackr.org:1337/announce",
    )

    @Volatile private var ready = false
    @Volatile private var nativeUnavailable = false
    @Volatile private var saveDir: File? = null
    private var session: SessionManager? = null
    private val handleRef = AtomicReference<TorrentHandle?>(null)
    private val infoHashRef = AtomicReference<Sha1Hash?>(null)
    private val fileIndexRef = AtomicReference<Int?>(null)
    private val videoFileRef = AtomicReference<File?>(null)
    private val httpServer = AtomicReference<StreamHttpServer?>(null)
    private val metadataLatch = AtomicBoolean(false)
    @Volatile private var lastSoftPiece: Int = -1
    /** Smoothed UI buffer % so large pieces don't leap. */
    @Volatile private var smoothedBufferPct: Double = 0.0
    /** Once the local HTTP stream is open, UI buffer is complete (100%). */
    @Volatile private var streamReadyLatched: Boolean = false

    @Volatile private var extraTrackers: List<String> = emptyList()

    /** Bytes per second of the playing file (size / duration), 0 when unknown. */
    @Volatile private var bytesPerSec: Double = 0.0
    @Volatile private var streamPieceLength: Long = 0
    @Volatile private var streamFirstPiece = 0
    @Volatile private var streamLastPiece = -1
    @Volatile private var streamNumPieces = 0
    @Volatile private var readaheadFrom = -1
    /** Where the download window starts now: the first piece still missing. */
    @Volatile private var windowAt = -1
    /** The player's reads and the stats tick both move the window. */
    private val windowLock = Any()
    /** The playing torrent's metadata, read once when it starts. */
    @Volatile private var streamInfo: TorrentInfo? = null

    val isSupported: Boolean get() = !nativeUnavailable
    val isActive: Boolean get() = handleRef.get()?.isValid == true

    /** Optional Jackett-harvested announce URLs (kept for ApiClient compat). */
    fun setExtraTrackers(trackers: List<String>) {
        extraTrackers = trackers
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .distinct()
            .take(40)
    }

    @Synchronized
    fun ensureInit(context: Context) {
        if (ready || nativeUnavailable) return
        try {
            // Load JNI deps explicitly — UnsatisfiedLinkError is an Error, not Exception.
            runCatching { System.loadLibrary("c++_shared") }
            runCatching { System.loadLibrary("torrent4j") }
            Log.i(TAG, "libtorrent ${LibTorrent.version()} / ${LibTorrent.libtorrent4jVersion()}")
            AppLog.i(TAG, "libtorrent ${LibTorrent.version()} / ${LibTorrent.libtorrent4jVersion()}")
            val dir = File(context.applicationContext.filesDir, "pb-streams")
            if (!dir.exists()) dir.mkdirs()
            saveDir = dir
            val sm = SessionManager()
            val pack = SettingsPack()
            // DHT/LSD run in the isolated :torrent process — UI survives a native crash.
            // Keeping them off made swarms tiny and downloads crawl.
            pack.setEnableDht(true)
            // Several routers so a cold DHT (every app start) bootstraps fast;
            // libtorrent's default is a single node.
            pack.setDhtBootstrapNodes(
                "dht.libtorrent.org:25401,router.bittorrent.com:6881," +
                    "router.utorrent.com:6881,dht.transmissionbt.com:6881",
            )
            pack.setEnableLsd(true)
            pack.connectionsLimit(maxPeers)
            pack.activeDownloads(8)
            pack.activeSeeds(4)
            pack.activeLimit(12)
            pack.downloadRateLimit(0)
            pack.uploadRateLimit(uploadLimit)
            pack.listenInterfaces("0.0.0.0:0")
            pack.maxPeerlistSize(4_000)
            applyStreamingTuning(pack)
            sm.start()
            sm.applySettings(pack)
            sm.maxConnections(maxPeers)
            sm.downloadRateLimit(0)
            sm.uploadRateLimit(uploadLimit)
            runCatching { sm.startDht() }
            sm.addListener(object : AlertListener {
                override fun types(): IntArray = intArrayOf(
                    AlertType.ADD_TORRENT.swig(),
                    AlertType.METADATA_RECEIVED.swig(),
                    AlertType.TORRENT_REMOVED.swig(),
                )

                override fun alert(alert: Alert<*>) {
                    try {
                        when (alert.type()) {
                            AlertType.ADD_TORRENT -> {
                                val h = (alert as AddTorrentAlert).handle()
                                if (h != null && h.isValid) {
                                    handleRef.set(h)
                                    runCatching { infoHashRef.set(h.infoHash()) }
                                }
                                AppLog.i(TAG, "ADD_TORRENT")
                            }
                            AlertType.METADATA_RECEIVED -> {
                                // Only flip the latch + stash info-hash. Do not poke the
                                // alert handle further — remap makes it crash-prone on ARM.
                                metadataLatch.set(true)
                                runCatching {
                                    val h = (alert as MetadataReceivedAlert).handle()
                                    if (h != null && h.isValid) {
                                        runCatching { infoHashRef.set(h.infoHash()) }
                                    }
                                }
                                AppLog.i(TAG, "METADATA_RECEIVED")
                            }
                            AlertType.TORRENT_REMOVED -> {
                                AppLog.i(TAG, "TORRENT_REMOVED")
                                handleRef.set(null)
                            }
                            else -> Unit
                        }
                    } catch (t: Throwable) {
                        AppLog.e(TAG, "alert handler", t)
                    }
                }
            })
            session = sm
            ready = true
            Log.i(TAG, "libtorrent session started save=$dir")
            AppLog.i(TAG, "libtorrent session started save=$dir (dht=on lsd=on connections=$maxPeers 64bit=${!singleThreaded})")
        } catch (t: Throwable) {
            nativeUnavailable = true
            Log.e(TAG, "libtorrent unavailable", t)
            AppLog.e(TAG, "libtorrent unavailable", t)
        }
    }

    suspend fun start(
        context: Context,
        magnet: String,
        season: Int? = null,
        episode: Int? = null,
        fileIndex: Int? = null,
        resumeMs: Long = 0L,
        durationMs: Long = 0L,
        onStats: ((LocalStreamStats) -> Unit)? = null,
    ): LocalStreamHandle = withContext(Dispatchers.IO) {
        ensureInit(context)
        if (!ready) {
            throw IllegalStateException(
                "On-device torrent streaming isn’t available on this device " +
                    "(native libtorrent missing for this CPU). Use an arm64/x86_64 build or device.",
            )
        }
        AppLog.i(TAG, "start magnet=${magnet.take(64)}… fileIndex=$fileIndex resumeMs=$resumeMs")
        // Keep previous pieces on disk — wipe only via clear-cache-on-exit.
        stop(deleteFiles = false)
        val sm = session ?: throw IllegalStateException("Torrent session not ready")
        val dir = saveDir ?: throw IllegalStateException("Save path missing")
        if (!dir.exists()) dir.mkdirs()
        runCatching { DownloadBudget.trim(dir) }.onFailure { AppLog.e(TAG, "download trim failed", it) }

        metadataLatch.set(false)
        // Keep magnet lean — stuffing dozens of trackers has crashed native on ARM TV.
        val magnetUri = slimMagnet(TorrentFilePicker.withoutSelection(magnet.trim()))
        AppLog.i(TAG, "download() len=${magnetUri.length}")
        try {
            // Nothing is wanted until the chosen file is switched on after
            // metadata. With default flags every file of a season pack was
            // wanted until then, so other episodes started downloading (and
            // their files appeared at full size).
            sm.download(magnetUri, dir, TorrentFlags.DEFAULT_DONT_DOWNLOAD)
        } catch (t: Throwable) {
            AppLog.e(TAG, "download() threw", t)
            throw t
        }
        AppLog.i(TAG, "download() returned — waiting metadata")

        val metaOk = withTimeoutOrNull(180_000L) {
            // CRITICAL: do not call torrentFile()/status() on the magnet handle
            // before metadata — that native path crashes armeabi-v7a BeyondTV.
            while (!metadataLatch.get()) {
                onStats?.invoke(LocalStreamStats.empty().copy(peers = 0, seeders = 0))
                delay(500)
            }
            true
        } == true
        AppLog.i(TAG, "metadata ok=$metaOk")
        if (!metaOk) {
            stop(deleteFiles = false)
            throw IllegalStateException("Couldn’t find enough peers to start this stream. Try another result.")
        }

        // SessionManager remaps magnet→torrent after metadata; alert handles go stale.
        // Give the native remap a moment before touching the handle again.
        delay(1_200)
        val handle = liveHandle(sm)
            ?: run {
                AppLog.e(TAG, "live handle missing after metadata")
                stop(deleteFiles = false)
                throw IllegalStateException("Couldn’t start this stream. Try another result.")
            }
        AppLog.i(TAG, "live handle ok hash=${infoHashRef.get()}")

        // Skip forceReannounce — it has crashed native right after metadata on ARM TVs.
        runCatching { injectTrackers(handle) }.onFailure {
            AppLog.e(TAG, "injectTrackers failed", it)
        }

        val info = runCatching { handle.torrentFile() }.getOrNull()
            ?: run {
                AppLog.e(TAG, "torrentFile() null after metadata")
                stop(deleteFiles = false)
                throw IllegalStateException("Couldn’t start this stream. Try another result.")
            }
        AppLog.i(TAG, "torrent info files=${info.numFiles()} pieceLength=${info.pieceLength()}")
        val chosen = fileIndex?.takeIf { it in 0 until info.numFiles() }
            ?: pickFile(info, season, episode, TorrentFilePicker.selectedIndex(magnet))
            ?: run {
                stop(deleteFiles = false)
                throw IllegalStateException("This source doesn’t contain a playable video file. Try another result.")
            }
        fileIndexRef.set(chosen)
        streamInfo = info
        AppLog.i(TAG, "chosen file index=$chosen name=${runCatching { info.files().fileName(chosen) }.getOrNull()}")

        // Switch the chosen file on (a file left at "don't download" is written
        // to libtorrent's parts file, not the file the stream server reads).
        // The change is applied asynchronously and then resets that file's
        // piece priorities, so wait until it's in before setting the piece
        // priorities and deadlines below, or they'd be wiped.
        runCatching { handle.filePriority(chosen, Priority.LOW) }
            .onFailure { AppLog.e(TAG, "file priority failed", it) }
        val fileOn = withTimeoutOrNull(5_000L) {
            while (runCatching { handle.filePriority(chosen) }.getOrNull() == Priority.IGNORE) delay(50)
            true
        } == true
        if (!fileOn) AppLog.e(TAG, "file priority not applied after 5s; continuing")

        // Deadlines (not sequential_download) drive streaming — sequential fights
        // playhead seeks and fills 0→resume (libtorrent streaming docs).
        runCatching { handle.unsetFlags(TorrentFlags.SEQUENTIAL_DOWNLOAD) }
        runCatching { handle.resume() }

        val fs = info.files()
        val fileSize = fs.fileSize(chosen)
        val pieceLength = info.pieceLength().coerceAtLeast(1)
        val firstPiece = (fs.fileOffset(chosen) / pieceLength).toInt()
        val lastPiece = ((fs.fileOffset(chosen) + fileSize - 1) / pieceLength).toInt()
        streamPieceLength = pieceLength.toLong()
        streamFirstPiece = firstPiece
        streamLastPiece = lastPiece
        streamNumPieces = info.numPieces()
        readaheadFrom = -1
        windowAt = -1
        noteDuration(fileSize, durationMs)

        // Resume/seek: aim the swarm at the playhead — never fill 0→resume.
        val wantResume = resumeMs > 2_000L
        val resumeRatio = if (wantResume) {
            if (durationMs > 0L) {
                (resumeMs.toDouble() / durationMs).coerceIn(0.0, 0.98)
            } else {
                // Prefer duration when known; else assume ~2.5 Mbps (1080p WEBRip).
                val assumedBps = 2_500_000.0
                ((resumeMs / 1000.0) * assumedBps / fileSize).coerceIn(0.0, 0.98)
            }
        } else {
            0.0
        }
        val playPiece = if (wantResume) {
            // The player resumes from the keyframe before the position, so
            // start ~8 MB early: a guess just past it cost a second piece wait.
            ((fs.fileOffset(chosen) + (fileSize * resumeRatio).toLong() - RESUME_BACK_BYTES) / pieceLength)
                .toInt()
                .coerceIn(firstPiece, lastPiece)
        } else {
            firstPiece
        }
        lastSoftPiece = playPiece

        // Container head the player reads first: an MP4 "faststart" index (moov)
        // is several MB on a long film, so 1 MB on resume left the player
        // waiting on skipped pieces before it could seek.
        val headBytes = if (isMp4(fs.fileName(chosen))) 8L * 1024 * 1024 else 4L * 1024 * 1024
        val headKeep = (headBytes / pieceLength).toInt().coerceIn(1, 16)
        val playWindow = windowPieces(pieceLength.toLong())
        // MKV cues / MP4 moov usually sit at the end of the file and the player
        // reads them right after the head, before its first frame.
        val tailPieces = if (needsTailIndex(fs.fileName(chosen))) {
            ((4L * 1024 * 1024) / pieceLength).toInt().coerceIn(1, 4)
        } else {
            0
        }
        // Starting: want only what the player needs to open the file (head,
        // first play pieces, index at the end). Once those are all requested,
        // idle peers re-request blocks stuck with slow ones ("end game"). With
        // the whole window wanted that never happened, and libtorrent's own
        // stall recovery for deadline pieces needs an average piece time it
        // doesn't have yet on a new torrent: the first piece sat on its last
        // 3 blocks for 12 s. The full window opens once these are in.
        applyWindow(
            handle,
            playPiece,
            headPieces = headKeep,
            tailPieces = tailPieces,
            windowOverride = startPieces(pieceLength.toLong()),
        )
        AppLog.i(
            TAG,
            "prioritized playhead=$playPiece headKeep=$headKeep window=$playWindow " +
                "of $lastPiece pieceLen=$pieceLength resume=$wantResume",
        )

        val videoRel = fs.filePath(chosen)
        val videoFile = File(dir, videoRel)
        videoFile.parentFile?.mkdirs()
        videoFileRef.set(videoFile)

        // Ready when playhead has a contiguous head — not when 0→resume is filled.
        // Need enough for Exo to open + first decode without a post-100% stall.
        val minPlayContiguous = startPieces(pieceLength.toLong()).coerceAtMost(playWindow)
        // On resume the playhead piece is a guess from the duration, so don't
        // hold the start for several of them: open once the head is in and let
        // the player's real reads steer the window.
        val minHeadContiguous = if (wantResume && playPiece > firstPiece + headKeep) {
            headKeep
        } else {
            minPlayContiguous
        }
        val readyEnough = withTimeoutOrNull(90_000L) {
            while (true) {
                val h = liveHandle(sm)
                if (h == null) {
                    delay(150)
                    continue
                }
                val st = runCatching { h.status() }.getOrNull()
                if (st == null) {
                    delay(150)
                    continue
                }
                fun countHave(from: Int, need: Int): Int {
                    var n = 0
                    while (n < need) {
                        val p = from + n
                        if (p > lastPiece) break
                        if (!runCatching { h.havePiece(p) }.getOrDefault(false)) break
                        n++
                    }
                    return n
                }
                val headHave = countHave(firstPiece, headKeep)
                val playHave = countHave(playPiece, minPlayContiguous)
                // No re-asserting here: priorities and deadlines were set once by
                // applyWindow. Re-setting a ~3 ms deadline every 150 ms kept the
                // first piece on libtorrent's slow time-critical path, and it
                // arrived after piece 1 and the tail index.
                val progress = fileProgress(h, chosen, fileSize)
                // Never use st.progress() here — IGNORE gap shrinks "wanted" so
                // progress hits ~1.0 as soon as the playhead window fills.
                val complete = progress >= 0.99
                val rate = st.downloadPayloadRate() / (1024.0 * 1024.0)
                val headOk = headHave >= minHeadContiguous || playPiece <= firstPiece
                val playOk = playHave >= minPlayContiguous ||
                    (playHave >= 1 && rate >= 0.35) ||
                    (wantResume && headHave >= headKeep && playHave >= 1)
                val headReady = complete || (headOk && playOk)
                // Accurate 0–100%: bytes ready at head+playhead vs bytes needed to start.
                val needBytes = (
                    minHeadContiguous.toLong() * pieceLength +
                        minPlayContiguous.toLong() * pieceLength
                    ).coerceAtLeast(pieceLength.toLong()).toDouble()
                val gotBytes = (
                    headHave.toLong() * pieceLength +
                        playHave.toLong() * pieceLength
                    ).toDouble().coerceAtMost(needBytes)
                // Credit partial blocks on the next missing playhead piece.
                val nextPlay = playPiece + playHave
                val partialFrac = if (!headReady && nextPlay <= lastPiece) {
                    runCatching {
                        h.getDownloadQueue().firstOrNull { it.pieceIndex() == nextPlay }
                            ?.let { pi ->
                                if (pi.blocksInPiece() > 0) {
                                    pi.finished().toDouble() / pi.blocksInPiece()
                                } else {
                                    0.0
                                }
                            } ?: 0.0
                    }.getOrDefault(0.0)
                } else {
                    0.0
                }
                val rawPct = when {
                    complete || headReady -> 100.0
                    else -> (((gotBytes + partialFrac * pieceLength) / needBytes) * 100.0)
                        .coerceIn(0.0, 99.0)
                }
                smoothedBufferPct = smoothBuffer(rawPct, snapComplete = headReady || complete)
                val stats = LocalStreamStats(
                    bufferPct = smoothedBufferPct,
                    downloadMbps = rate,
                    seeders = st.numSeeds().coerceAtLeast(0),
                    peers = st.numPeers().coerceAtLeast(0),
                    ready = headReady,
                    torrentComplete = complete,
                )
                onStats?.invoke(stats)
                val now = System.currentTimeMillis()
                if (now - lastStartLogMs >= 3_000L) {
                    lastStartLogMs = now
                    // Where the bandwidth is going while the player waits:
                    // pieces in flight (blocks finished / in piece).
                    val inFlight = runCatching {
                        h.getDownloadQueue()
                            .sortedBy { it.pieceIndex() }
                            .take(10)
                            .joinToString(",") { "${it.pieceIndex()}:${it.finished()}/${it.blocksInPiece()}" }
                    }.getOrDefault("?")
                    AppLog.i(
                        TAG,
                        "starting peers=${stats.peers} seeds=${stats.seeders} rate=%.2fMB/s head=$headHave/$minHeadContiguous play=$playHave/$minPlayContiguous fetching=[$inFlight]"
                            .format(rate),
                    )
                }
                if (headReady) {
                    AppLog.i(
                        TAG,
                        "head ready playHave=$playHave/$minPlayContiguous headHave=$headHave " +
                            "playPiece=$playPiece rate=$rate",
                    )
                    return@withTimeoutOrNull true
                }
                delay(150)
            }
            @Suppress("UNREACHABLE_CODE")
            false
        } == true
        if (!readyEnough) {
            val h = liveHandle(sm)
            val peers = runCatching { h?.status()?.numPeers() ?: 0 }.getOrDefault(0)
            val got = if (h != null) {
                runCatching { fileProgress(h, chosen, fileSize) }.getOrDefault(0.0)
            } else {
                0.0
            }
            if (got < 0.001 && peers <= 0) {
                stop(deleteFiles = true)
                throw IllegalStateException("Couldn’t find enough peers to start this stream. Try another result.")
            }
        }

        // Start-up pieces are in: open the full read-ahead window.
        liveHandle(sm)?.let { applyWindow(it, playPiece) }

        val server = StreamHttpServer(
            handleProvider = { liveHandle(sm) },
            fileIndex = chosen,
            file = videoFile,
            fileSize = fileSize,
            onReadPiece = { piece -> liveHandle(sm)?.let { readaheadAt(it, piece) } },
            onStuck = { piece, waited -> liveHandle(sm)?.let { rescue(it, piece, waited) } ?: false },
            onSeek = { piece -> liveHandle(sm)?.let { jumpTo(it, piece) } },
        )
        server.start()
        httpServer.set(server)
        streamReadyLatched = true
        smoothedBufferPct = 100.0
        val url = server.url
        AppLog.i(TAG, "stream ready url=$url file=${videoFile.name} size=$fileSize")
        Log.i(TAG, "stream ready url=$url file=${videoFile.name} size=$fileSize")
        // Final tick so UI hits 100% before Exo opens.
        onStats?.invoke(
            LocalStreamStats(
                bufferPct = 100.0,
                downloadMbps = runCatching {
                    liveHandle(sm)?.status()?.downloadPayloadRate()?.div(1024.0 * 1024.0)
                }.getOrNull() ?: 0.0,
                seeders = runCatching { liveHandle(sm)?.status()?.numSeeds() ?: 0 }.getOrDefault(0),
                peers = runCatching { liveHandle(sm)?.status()?.numPeers() ?: 0 }.getOrDefault(0),
                ready = true,
                torrentComplete = false,
            ),
        )
        LocalStreamHandle(
            sessionId = "local-${System.currentTimeMillis()}",
            url = url,
            magnet = magnet,
            fileIndex = chosen,
        )
    }

    /** Prefer session.find(infoHash) — alert handles go stale after magnet metadata remap. */
    private fun liveHandle(sm: SessionManager): TorrentHandle? {
        val hash = infoHashRef.get()
        if (hash != null) {
            val found = runCatching { sm.find(hash) }.getOrNull()
            if (found != null && found.isValid) {
                handleRef.set(found)
                return found
            }
        }
        val cached = handleRef.get()
        if (cached != null && cached.isValid) {
            runCatching { infoHashRef.set(cached.infoHash()) }
            return cached
        }
        return null
    }

    fun currentStats(): LocalStreamStats? {
        val sm = session ?: return null
        val handle = liveHandle(sm) ?: return null
        val idx = fileIndexRef.get() ?: 0
        return try {
            // With the piece map: asking piece by piece blocked libtorrent's
            // network thread once per buffered piece, every second.
            val st = handle.status(TorrentHandle.QUERY_PIECES)
            // Read once per stream: torrentFile() copies the whole torrent's
            // metadata over JNI, and stats are polled every second.
            val info = streamInfo ?: handle.torrentFile()
            val fileSize = info?.files()?.fileSize(idx) ?: st.totalWanted().coerceAtLeast(1)
            val progress = fileProgress(handle, idx, fileSize)
            val complete = progress >= 0.99
            val ahead = if (streamReadyLatched) readyAhead(st) else 0
            if (streamReadyLatched) {
                logStreamHealth(handle, st, ahead)
                // Keep the swarm busy in order while the player isn't reading.
                if (!complete) slideWindow(handle, st)
            }
            if (streamReadyLatched || complete) {
                smoothedBufferPct = 100.0
                return LocalStreamStats(
                    bufferPct = 100.0,
                    downloadMbps = st.downloadPayloadRate() / (1024.0 * 1024.0),
                    seeders = st.numSeeds().coerceAtLeast(0),
                    peers = st.numPeers().coerceAtLeast(0),
                    ready = true,
                    torrentComplete = complete,
                    downloadedTo = if (complete) 1.0 else downloadedToFraction(ahead),
                )
            }
            val playheadPct = playheadBufferPct(handle, info, idx)
            smoothedBufferPct = smoothBuffer(playheadPct, snapComplete = playheadPct >= 99.5)
            LocalStreamStats(
                bufferPct = smoothedBufferPct,
                downloadMbps = st.downloadPayloadRate() / (1024.0 * 1024.0),
                seeders = st.numSeeds().coerceAtLeast(0),
                peers = st.numPeers().coerceAtLeast(0),
                ready = playheadPct >= 99.0 || complete,
                torrentComplete = complete,
            )
        } catch (_: Throwable) {
            null
        }
    }

    /** How far into the file the data is unbroken from the playhead (0–1), for the seek bar. */
    private fun downloadedToFraction(ahead: Int): Double {
        val from = readaheadFrom
        val first = streamFirstPiece
        val last = streamLastPiece
        if (from < 0 || last < first) return 0.0
        return ((from + ahead - first).toDouble() / (last - first + 1)).coerceIn(0.0, 1.0)
    }

    /** Pieces downloaded without a gap from the reader on; [st] carries the piece map. */
    private fun readyAhead(st: TorrentStatus): Int {
        val from = readaheadFrom
        if (from < 0 || streamLastPiece < 0) return 0
        val have = st.pieces()
        return contiguousFrom(from, minOf(streamLastPiece, have.size() - 1)) { have.getBit(it) }
    }

    /**
     * Playhead runway as accurate 0–100%: contiguous (+partial) bytes at the
     * resume/play position vs the bytes needed for a smooth start (~start window).
     */
    private fun playheadBufferPct(handle: TorrentHandle, info: org.libtorrent4j.TorrentInfo?, idx: Int): Double {
        if (info == null) return 0.0
        val fs = info.files()
        val fileSize = fs.fileSize(idx)
        if (fileSize <= 0) return 0.0
        val pieceLength = info.pieceLength().coerceAtLeast(1)
        val first = (fs.fileOffset(idx) / pieceLength).toInt()
        val last = ((fs.fileOffset(idx) + fileSize - 1) / pieceLength).toInt()
        val from = if (lastSoftPiece >= 0) lastSoftPiece.coerceIn(first, last) else first
        // Match startup gate: enough contiguous playhead for Exo to open.
        val needPieces = startPieces(pieceLength.toLong()).coerceAtMost(last - from + 1).coerceAtLeast(1)
        val needBytes = needPieces.toDouble() * pieceLength
        var haveBytes = 0.0
        var p = from
        while (haveBytes < needBytes && p <= last) {
            if (runCatching { handle.havePiece(p) }.getOrDefault(false)) {
                haveBytes += pieceLength.toDouble()
                p++
                continue
            }
            val partial = runCatching {
                handle.getDownloadQueue().firstOrNull { it.pieceIndex() == p }
            }.getOrNull()
            if (partial != null && partial.blocksInPiece() > 0) {
                haveBytes += pieceLength.toDouble() *
                    (partial.finished().toDouble() / partial.blocksInPiece())
            }
            break
        }
        return ((haveBytes / needBytes) * 100.0).coerceIn(0.0, 100.0)
    }

    /** Ease toward raw %; snap to 100 when the stream is actually ready. */
    private fun smoothBuffer(raw: Double, snapComplete: Boolean = false): Double {
        if (snapComplete || raw >= 99.5) return 100.0
        val prev = smoothedBufferPct
        val alpha = when {
            raw - prev > 15 -> 0.55 // catch up on big piece completes
            else -> 0.40
        }
        val next = when {
            raw <= prev -> raw
            else -> prev + (raw - prev) * alpha
        }
        // Never stall forever just below the target.
        return if (raw - next < 1.5) raw.coerceIn(0.0, 100.0) else next.coerceIn(0.0, 100.0)
    }

    /**
     * Move the download window to [positionMs].
     * @param aggressive user scrub — clear old deadlines and demote behind the playhead.
     *                   Soft playhead nudges must pass false so we don't thrash the swarm
     *                   (that caused underruns → black screen / player error).
     */
    /**
     * While paused the player stops reading, so the window stops moving and only
     * scattered pieces of the rest would arrive. Keep filling in order from the
     * playhead instead, so a long pause means smooth playback after it.
     */
    fun fillWhilePaused() {
        val handle = liveHandle(session ?: return) ?: return
        val last = streamLastPiece
        if (last < 0) return
        val st = runCatching { handle.status(TorrentHandle.QUERY_PIECES) }.getOrNull() ?: return
        val p = readaheadFrom.coerceAtLeast(streamFirstPiece) + readyAhead(st)
        if (p <= last) readaheadAt(handle, p, force = true)
    }

    fun seekTo(positionMs: Long, durationMs: Long, aggressive: Boolean = true) {
        val sm = session ?: return
        val handle = liveHandle(sm) ?: return
        val idx = fileIndexRef.get() ?: return
        if (positionMs < 0) return
        try {
            val info = streamInfo ?: runCatching { handle.torrentFile() }.getOrNull() ?: return
            val fs = info.files()
            val fileSize = fs.fileSize(idx)
            if (fileSize <= 0) return
            // Only skip retarget when the *file* is fully on disk — st.progress()
            // hits ~1.0 early when the IGNORE gap shrinks totalWanted.
            val filePct = fileProgress(handle, idx, fileSize)
            if (filePct >= 0.99) return
            noteDuration(fileSize, durationMs)
            val pieceLength = info.pieceLength().coerceAtLeast(1)
            val ratio = if (durationMs > 0) {
                (positionMs.toDouble() / durationMs).coerceIn(0.0, 0.98)
            } else {
                val assumedBps = 2_500_000.0
                ((positionMs / 1000.0) * assumedBps / fileSize).coerceIn(0.0, 0.98)
            }
            val offset = (fileSize * ratio).toLong()
            val piece = ((fs.fileOffset(idx) + offset) / pieceLength).toInt()

            // Deadlines only — sequential_download / setSequentialRange fight seeks
            // (libtorrent streaming docs + libtorrent_flutter).
            runCatching { handle.unsetFlags(TorrentFlags.SEQUENTIAL_DOWNLOAD) }
            if (aggressive) {
                // Once the player streams over HTTP, its next Range request
                // names the exact byte and moves the window there (jumpTo).
                // Doing it here from position / duration guessed the wrong
                // place and kept the old window downloading.
                // Free the player's stuck read so its new request comes now.
                httpServer.get()?.abortWaiting()
                if (httpServer.get() == null) jumpTo(handle, piece)
            } else {
                // Soft playhead nudge: refresh the read-ahead deadlines only.
                if (lastSoftPiece < 0 || kotlin.math.abs(piece - lastSoftPiece) >= 3) {
                    lastSoftPiece = piece
                }
                // Once the player is reading, its real byte position beats this
                // estimate from position / duration (they can be tens of MB apart).
                val anchor = if (httpServer.get() != null && readaheadFrom >= 0) readaheadFrom else piece
                readaheadAt(handle, anchor, force = true)
            }
            handle.resume()
            AppLog.i(
                TAG,
                "seekTo pos=$positionMs dur=$durationMs piece=$piece aggressive=$aggressive",
            )
            // Never probe HTTP while Exo is already reading — competing Range
            // clients on our single-threaded stream server caused black screens.
        } catch (t: Throwable) {
            Log.w(TAG, "seekTo failed", t)
            AppLog.e(TAG, "seekTo failed", t)
        }
    }

    @Synchronized
    fun stop(deleteFiles: Boolean = true) {
        httpServer.getAndSet(null)?.stopQuietly()
        val sm = session
        val handle = handleRef.getAndSet(null)
        infoHashRef.set(null)
        fileIndexRef.set(null)
        streamInfo = null
        videoFileRef.set(null)
        metadataLatch.set(false)
        lastSoftPiece = -1
        smoothedBufferPct = 0.0
        streamReadyLatched = false
        bytesPerSec = 0.0
        streamLastPiece = -1
        streamNumPieces = 0
        readaheadFrom = -1
        windowAt = -1
        if (handle != null && handle.isValid && sm != null) {
            try {
                if (deleteFiles) {
                    sm.remove(handle, session_handle.delete_files)
                } else {
                    sm.remove(handle)
                }
            } catch (t: Throwable) {
                Log.w(TAG, "remove torrent failed", t)
                runCatching { sm.remove(handle) }
            }
        }
    }

    /** Stop torrents and delete all on-device stream pieces. */
    @Synchronized
    fun purge(context: Context) {
        stop(deleteFiles = true)
        val roots = listOfNotNull(
            saveDir,
            File(context.applicationContext.filesDir, "pb-streams"),
            File(context.applicationContext.cacheDir, "pb-streams"),
            context.applicationContext.externalCacheDir?.let { File(it, "pb-streams") },
        )
        for (root in roots) {
            runCatching {
                if (root.exists()) root.deleteRecursively()
                root.mkdirs()
            }
        }
        StreamDownloads.wipePlayerCaches(context)
    }

    private fun fileProgress(handle: TorrentHandle, index: Int, fileSize: Long): Double {
        if (fileSize <= 0) return handle.status().progress().toDouble()
        return try {
            val got = handle.fileProgress().getOrNull(index) ?: 0L
            (got.toDouble() / fileSize).coerceIn(0.0, 1.0)
        } catch (_: Throwable) {
            handle.status().progress().toDouble()
        }
    }

    @Volatile private var lastHealthLogMs = 0L
    private var lastStartLogMs = 0L

    /** Every 10 s while streaming: speed, peers and how much is ready past the reader. */
    private fun logStreamHealth(handle: TorrentHandle, st: TorrentStatus, ahead: Int) {
        val now = System.currentTimeMillis()
        if (now - lastHealthLogMs < 10_000L) return
        lastHealthLogMs = now
        val from = readaheadFrom
        val last = streamLastPiece
        if (from < 0 || last < 0) return
        val secs = ahead * streamPieceLength / planBytesPerSec()
        // Pieces being fetched right now: shows whether bandwidth is at the reader.
        val inFlight = runCatching {
            handle.getDownloadQueue().map { it.pieceIndex() }.sorted().take(12).joinToString(",")
        }.getOrDefault("?")
        AppLog.i(
            TAG,
            "health rate=%.2fMB/s peers=%d seeds=%d reader=%d ready_ahead=%d pieces (~%.0fs) fetching=[%s]".format(java.util.Locale.US, 
                st.downloadPayloadRate() / 1048576.0, st.numPeers(), st.numSeeds(), from, ahead, secs, inFlight,
            ),
        )
    }

    /**
     * Pieces the player needs at the playhead before it opens: about 4 MB,
     * at least one piece. Counting pieces alone made a 64 MB-piece torrent
     * wait for 128 MB (minutes on a slow swarm) before the first frame.
     */
    private fun startPieces(pieceLength: Long): Int {
        val byBytes = ((START_BYTES + pieceLength - 1) / pieceLength.coerceAtLeast(1)).toInt()
        val cap = when {
            pieceLength >= 1_000_000 -> 2
            pieceLength >= 512_000 -> 3
            else -> 4
        }
        return byBytes.coerceIn(1, cap)
    }

    private fun noteDuration(fileSize: Long, durationMs: Long) {
        if (fileSize > 0 && durationMs > 60_000L) {
            bytesPerSec = fileSize * 1000.0 / durationMs
        }
    }

    /** Bitrate to plan with: the real one when the duration is known, else ~12 Mbps. */
    private fun planBytesPerSec(): Double = bytesPerSec.takeIf { it > 0 } ?: 1_500_000.0

    /** Pieces in the full window, once enough is ready ahead of the reader. */
    private fun windowPieces(pieceLength: Long): Int =
        windowSize(planBytesPerSec(), pieceLength, readyBytes = Double.MAX_VALUE, rate = 0)

    private fun downloadRate(handle: TorrentHandle): Int =
        runCatching { handle.status().downloadPayloadRate() }.getOrDefault(0)

    /** The player jumped to [piece] (seek / resume): move the window there. */
    private fun jumpTo(handle: TorrentHandle, piece: Int) {
        if (streamLastPiece < 0) return
        // The pre-start buffer % measures from here.
        lastSoftPiece = piece.coerceIn(streamFirstPiece, streamLastPiece)
        applyWindow(handle, piece)
        runCatching { handle.resume() }
        AppLog.i(TAG, "jump to piece ${piece.coerceIn(streamFirstPiece, streamLastPiece)} (window ${windowPieces(streamPieceLength)} of $streamLastPiece)")
    }

    /** The player's reading entered [piece]: slide the window along. */
    private fun readaheadAt(handle: TorrentHandle, piece: Int, force: Boolean = false) {
        val last = streamLastPiece
        if (last < 0) return
        val from = piece.coerceIn(streamFirstPiece, last)
        if (!force && from == readaheadFrom) return
        readaheadFrom = from
        val st = runCatching { handle.status(TorrentHandle.QUERY_PIECES) }.getOrNull()
        if (st == null) applyWindow(handle, from, keepDeadlines = true) else slideWindow(handle, st)
    }

    /**
     * Start the window at the first piece missing after the reader, so the film
     * fills in order. Wanting all the rest of it at once let fast peers fetch
     * pieces far ahead while the reader's next one sat with a slow peer.
     */
    private fun slideWindow(handle: TorrentHandle, st: TorrentStatus) = synchronized(windowLock) {
        val reader = readaheadFrom
        if (reader < 0) return
        val next = reader + readyAhead(st)
        if (next > streamLastPiece || next == windowAt) return
        applyWindow(handle, next, reader = reader, keepDeadlines = true, rate = st.downloadPayloadRate())
    }

    /**
     * The player is stuck on [piece], which some slow peer holds. libtorrent
     * asks a second peer only when a peer has nothing else to fetch, so want
     * just the next few pieces until it arrives.
     */
    private fun rescue(handle: TorrentHandle, piece: Int, waitedMs: Long): Boolean {
        val rate = downloadRate(handle)
        if (!isStuck(waitedMs, streamPieceLength, rate)) return false
        AppLog.i(TAG, "piece $piece stuck for ${waitedMs}ms at ${rate / 1024}KB/s: asking more peers")
        // Stays narrow until the piece is in: then the window slides on, full again.
        applyWindow(handle, piece, windowOverride = startPieces(streamPieceLength), keepDeadlines = true)
        return true
    }

    /**
     * Reader-driven window, the approach of Stremio's streaming server,
     * TorrServer and the desktop engine: a piece's priority falls with its
     * distance from where the player reads, and libtorrent's normal picker
     * does the downloading. The window is small while little is ready
     * ([windowSize]).
     *
     * - behind the reader and outside the file: not downloaded
     * - next 2 pieces: top; next 2: 6; first half of the window: 5; rest: 4
     * - past the window: not downloaded yet; the window slides on as pieces
     *   arrive ([slideWindow])
     * - [headPieces] at the file's start and [tailPieces] at its end (the
     *   container index the player reads before the first frame): 7 and 6
     *
     * One prioritizePieces call: per-piece calls re-sort the picker each time.
     */
    private fun applyWindow(
        handle: TorrentHandle,
        piece: Int,
        headPieces: Int = 0,
        tailPieces: Int = 0,
        windowOverride: Int? = null,
        reader: Int = piece,
        keepDeadlines: Boolean = false,
        rate: Int = downloadRate(handle),
    ) = synchronized(windowLock) {
        val first = streamFirstPiece
        val last = streamLastPiece
        val total = streamNumPieces
        if (last < 0 || total <= last) return
        val from = piece.coerceIn(first, last)
        readaheadFrom = reader.coerceIn(first, last)
        windowAt = from
        val readyBytes = (from - readaheadFrom).coerceAtLeast(0) * streamPieceLength.toDouble()
        val thin = isThin(readyBytes, planBytesPerSec())
        val window = windowOverride ?: windowSize(planBytesPerSec(), streamPieceLength, readyBytes, rate)
        val prios = windowPriorities(total, first, last, from, window, headPieces, tailPieces)
        // Only a jump clears the deadlines: clearing restarts libtorrent's
        // clock for late pieces and can cancel requests already on their way.
        // Pieces that left the window lose theirs with their priority.
        if (!keepDeadlines) runCatching { handle.clearPieceDeadlines() }
        runCatching { handle.prioritizePieces(prios) }
            .onFailure { AppLog.e(TAG, "window priorities failed", it) }
        // Little ready: up to 17 pieces are due at once, a few ms apart.
        // Otherwise the next two, in half the time playback needs to reach
        // them (1 s at least): a deadline that's always due keeps a piece on
        // libtorrent's slow time-critical path.
        val rush = thin && headPieces == 0
        val msPerPiece = streamPieceLength * 1000.0 / planBytesPerSec()
        val due = buildList {
            for (i in 0 until headPieces) add(first + i)
            for (i in 0 until minOf(if (rush) RUSH else 2, window)) add(from + i)
        }.filter { it in first..last }.distinct()
        due.forEachIndexed { i, p ->
            if (runCatching { handle.havePiece(p) }.getOrDefault(false)) return@forEachIndexed
            val ms = if (rush) i * 80 else ((i + 1) * msPerPiece * 0.5).toInt().coerceIn(1_000, 30_000)
            runCatching { handle.setPieceDeadline(p, ms) }
        }
    }

    private fun isMp4(name: String): Boolean =
        name.substringAfterLast('.', "").lowercase() in setOf("mp4", "m4v", "mov")

    private fun needsTailIndex(name: String): Boolean =
        name.substringAfterLast('.', "").lowercase() in setOf("mkv", "webm", "mp4", "m4v", "mov")

    private fun injectTrackers(handle: TorrentHandle) {
        // Server's live list first: it is refreshed every 12h, the fallback isn't.
        val list = (extraTrackers + publicTrackers).distinct().take(20)
        for (tr in list) {
            runCatching { handle.addTracker(AnnounceEntry(tr)) }
        }
        // Do NOT forceReannounce here — native crash on BeyondTV after metadata.
    }

    /**
     * Give the magnet live trackers from the start, so metadata (which needs
     * peers) isn't left to the magnet's own, often dead, trackers and DHT.
     * The server's list goes first, then the built-in one, up to
     * [MAX_MAGNET_TRACKERS] in all: stuffing dozens has crashed native on ARM.
     */
    private fun slimMagnet(magnet: String): String =
        withTrackers(magnet.trim(), extraTrackers + publicTrackers, MAX_MAGNET_TRACKERS)

    private fun pickFile(info: TorrentInfo, season: Int?, episode: Int?, hint: Int?): Int? {
        val fs = info.files()
        val entries = (0 until info.numFiles()).map { i ->
            // Full path, so "Season 1/05 - Title.mkv" packs match too.
            TorrentFilePicker.Entry(i, runCatching { fs.filePath(i) }.getOrElse { fs.fileName(i) }, fs.fileSize(i))
        }
        return TorrentFilePicker.pick(entries, season, episode, hint)
    }

    /**
     * Same peer and piece tuning as the desktop engine (torrent_bridge.cpp).
     * On libtorrent's defaults the TV announced to one tracker, opened 30
     * connections a second with 15 s timeouts, fetched each piece from a
     * single peer and dropped seeds after every streaming window — so it
     * found peers late and started playback much slower than desktop.
     */
    private fun applyStreamingTuning(pack: SettingsPack) {
        val i = { k: settings_pack.int_types, v: Int -> pack.setInteger(k.swigValue(), v) }
        val b = { k: settings_pack.bool_types, v: Boolean -> pack.setBoolean(k.swigValue(), v) }
        runCatching {
            // Find and connect to peers fast.
            b(settings_pack.bool_types.announce_to_all_trackers, true)
            b(settings_pack.bool_types.announce_to_all_tiers, true)
            i(settings_pack.int_types.connection_speed, maxPeers)
            i(settings_pack.int_types.torrent_connect_boost, maxPeers)
            b(settings_pack.bool_types.smooth_connects, false)
            i(settings_pack.int_types.min_reconnect_time, 5)
            i(settings_pack.int_types.max_failcount, 3)
            i(settings_pack.int_types.peer_connect_timeout, 5)
            i(settings_pack.int_types.handshake_timeout, 5)
            i(settings_pack.int_types.dht_announce_interval, 60)
            b(settings_pack.bool_types.enable_upnp, true)
            b(settings_pack.bool_types.enable_natpmp, true)
            // Streams only want a sliding window, so libtorrent keeps thinking
            // the torrent is finished; keep the seeds connected.
            b(settings_pack.bool_types.close_redundant_connections, false)
            b(settings_pack.bool_types.allow_multiple_connections_per_ip, true)
            // Pieces near the playhead come from many peers at once.
            i(settings_pack.int_types.whole_pieces_threshold, 0)
            i(settings_pack.int_types.piece_timeout, 5)
            i(settings_pack.int_types.request_timeout, 5)
            i(settings_pack.int_types.request_queue_time, 1)
            i(settings_pack.int_types.max_out_request_queue, 500)
            b(settings_pack.bool_types.strict_end_game_mode, false)
            b(settings_pack.bool_types.prioritize_partial_pieces, true)
            b(settings_pack.bool_types.piece_extent_affinity, true)
            i(settings_pack.int_types.initial_picker_threshold, 0)
            i(settings_pack.int_types.predictive_piece_announce, 500)
            // Reciprocate so peers unchoke us sooner.
            i(settings_pack.int_types.unchoke_slots_limit, -1)
            // Encrypted handshake first (gets past ISP throttling), plaintext allowed.
            i(settings_pack.int_types.in_enc_policy, settings_pack.enc_policy.pe_enabled.swigValue())
            i(settings_pack.int_types.out_enc_policy, settings_pack.enc_policy.pe_enabled.swigValue())
            i(settings_pack.int_types.allowed_enc_level, settings_pack.enc_level.pe_both.swigValue())
            // TVs have little RAM: a modest write queue instead of desktop's 64 MB.
            i(settings_pack.int_types.max_queued_disk_bytes, 16 * 1024 * 1024)
        }.onFailure { Log.w(TAG, "streaming tuning not applied", it) }
    }
}

data class LocalStreamHandle(
    val sessionId: String,
    val url: String,
    val magnet: String,
    val fileIndex: Int,
)

data class LocalStreamStats(
    val bufferPct: Double,
    val downloadMbps: Double,
    val seeders: Int,
    val peers: Int,
    val ready: Boolean,
    val torrentComplete: Boolean = false,
    /** Share of the file downloaded without gaps from the playhead (0–1). */
    val downloadedTo: Double = 0.0,
) {
    companion object {
        fun empty() = LocalStreamStats(0.0, 0.0, 0, 0, false)
    }

}

/**
 * [magnet] with trackers from [candidates] appended (skipping ones it already
 * has) until it has [max] in all. Not a magnet: returned as is.
 */
internal fun withTrackers(magnet: String, candidates: List<String>, max: Int): String {
    if (!magnet.lowercase().startsWith("magnet:")) return magnet
    var uri = magnet
    var count = Regex("[?&]tr=").findAll(uri).count()
    for (tr in candidates.map { it.trim() }.filter { it.isNotEmpty() }.distinct()) {
        if (count >= max) break
        val enc = URLEncoder.encode(tr, "UTF-8")
        if (uri.contains(enc) || uri.contains(tr)) continue
        uri = "$uri&tr=$enc"
        count++
    }
    return uri
}

/**
 * Whether a piece waited for [waitedMs] is stuck with a slow peer rather than
 * just slow: twice what it should take at the current rate, 0.75 s at least.
 */
internal fun isStuck(waitedMs: Long, pieceLength: Long, bytesPerSec: Int): Boolean =
    waitedMs >= maxOf(750L, 2_000L * pieceLength / bytesPerSec.coerceAtLeast(64 * 1024))

/** Less than 10 s of video ready ahead of the reader. */
internal fun isThin(readyBytes: Double, bytesPerSec: Double): Boolean = readyBytes < bytesPerSec * 10

/**
 * Pieces to download past the first missing one: ~90 s of video, 32-192 MB.
 * With little ready ([isThin]) only what the swarm brings in about 2 s (4 MB
 * at least): fast peers then run out of new blocks quickly and also ask for
 * the ones slow peers sit on, instead of fetching pieces needed later.
 */
internal fun windowSize(bytesPerSec: Double, pieceLength: Long, readyBytes: Double, rate: Int): Int {
    val mb = 1024.0 * 1024
    val full = (bytesPerSec * LocalTorrentEngine.READAHEAD_SECONDS).coerceIn(32 * mb, 192 * mb)
    val thin = isThin(readyBytes, bytesPerSec)
    val bytes = if (thin) (rate * 2.0).coerceIn(4 * mb, full) else full
    return (bytes / pieceLength.coerceAtLeast(1)).toInt().coerceIn(if (thin) 4 else 8, 384)
}

/** How many pieces in a row, from [from] to at most [last], are [have]. */
internal inline fun contiguousFrom(from: Int, last: Int, have: (Int) -> Boolean): Int {
    var p = from
    while (p <= last && have(p)) p++
    return p - from
}

/**
 * Piece priorities for [applyWindow] (see there): reading at [from], file
 * pieces [first]..[last] of [total], window of [window] pieces.
 */
internal fun windowPriorities(
    total: Int,
    first: Int,
    last: Int,
    from: Int,
    window: Int,
    headPieces: Int = 0,
    tailPieces: Int = 0,
): Array<Priority> {
    val prios = Priority.array(Priority.IGNORE, total)
    for (p in from..last) {
        val d = p - from
        prios[p] = when {
            d >= window -> Priority.IGNORE
            d < 2 -> Priority.TOP_PRIORITY
            d < 4 -> Priority.SIX
            d < window / 2 -> Priority.FIVE
            else -> Priority.DEFAULT
        }
    }
    for (i in 0 until tailPieces) {
        val p = last - i
        if (p >= first && p >= from + 2) prios[p] = Priority.SIX
    }
    for (i in 0 until headPieces) {
        val p = first + i
        if (p <= last) prios[p] = Priority.TOP_PRIORITY
    }
    return prios
}
