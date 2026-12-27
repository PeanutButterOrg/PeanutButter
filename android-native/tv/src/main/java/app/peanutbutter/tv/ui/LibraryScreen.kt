package app.peanutbutter.tv.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.LocalBringIntoViewSpec
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.GridItemSpan
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.itemsIndexed
import androidx.compose.foundation.lazy.grid.rememberLazyGridState
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.BasicText
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusProperties
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.focusRestorer
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.tv.material3.Icon
import app.peanutbutter.core.TitleItem
import app.peanutbutter.tv.ui.compose.PbTab
import app.peanutbutter.tv.ui.compose.PbColors
import app.peanutbutter.tv.ui.compose.PbSize
import app.peanutbutter.tv.ui.compose.PbSpinner
import app.peanutbutter.tv.ui.compose.PbSpace
import app.peanutbutter.tv.ui.compose.PbType
import app.peanutbutter.tv.ui.compose.PosterCard
import app.peanutbutter.tv.ui.compose.RowScroll
import app.peanutbutter.tv.ui.compose.WideCard
import app.peanutbutter.tv.ui.compose.pbClick
import app.peanutbutter.tv.ui.compose.pbFocusRing
import app.peanutbutter.tv.ui.compose.titleProgress

/** My List or Watched; [LibraryActivity] loads it. */
class LibraryState {
    var title by mutableStateOf("")
    var emptyMessage by mutableStateOf("")
    /** My List: titles you've started, as wide cards above the grid. */
    var keepWatching by mutableStateOf(false)
    /** Newest first, as the server returns them. */
    val items = mutableStateListOf<TitleItem>()
    var loading by mutableStateOf(true)
}

private val gutter = PbSpace.gutterTv
private val gap = 14.dp

/**
 * The desktop's LibraryPage: back and a big title with counts, All / Movies /
 * Series, Recently added / A–Z; then Keep watching (My List) and the grid.
 * The header stays put; only the titles scroll under it.
 */
@OptIn(ExperimentalFoundationApi::class, ExperimentalComposeUiApi::class)
@Composable
fun LibraryScreen(state: LibraryState, onBack: () -> Unit, onOpen: (TitleItem) -> Unit) {
    var kind by remember { mutableStateOf<String?>(null) }
    var az by remember { mutableStateOf(false) }
    val grid = rememberLazyGridState()
    val tabs = remember { List(3) { FocusRequester() } }
    val titles = remember { FocusRequester() }
    var inHeader by remember { mutableStateOf(true) }
    fun focusTab() = runCatching {
        tabs[when (kind) { "MOVIE" -> 1; "SERIES" -> 2; else -> 0 }].requestFocus()
    }

    // Back goes up to the tabs, the list staying where it is.
    BackHandler { if (inHeader) onBack() else focusTab() }
    LaunchedEffect(state.loading) { if (!state.loading) focusTab() }

    val all = state.items.toList()
    val shown = remember(all, kind, az) {
        val picked = if (kind == null) all else all.filter { (it.kind == "MOVIE") == (kind == "MOVIE") }
        if (az) picked.sortedBy { it.title.lowercase() } else picked
    }
    // Another tab or order starts at the top of its list.
    LaunchedEffect(kind, az) { grid.scrollToItem(0) }
    val started = remember(shown, state.keepWatching) {
        if (state.keepWatching) shown.filter { titleProgress(it) > 0.02f && !it.watched } else emptyList()
    }
    val counts = remember(all) {
        val movies = all.count { it.kind == "MOVIE" }
        val series = all.size - movies
        listOf(
            "${all.size} title${if (all.size == 1) "" else "s"}",
            listOfNotNull(
                if (movies > 0) "$movies movie${if (movies == 1) "" else "s"}" else null,
                if (series > 0) "$series series" else null,
            ).joinToString(", "),
        ).filter { it.isNotEmpty() }.joinToString("  ·  ")
    }

    Column(Modifier.fillMaxSize().background(PbColors.ground)) {
        Column(
            Modifier
                .fillMaxWidth()
                .onFocusChanged { inHeader = it.hasFocus }
                .focusProperties { if (shown.isNotEmpty()) down = titles }
                .padding(start = gutter, end = gutter, top = 16.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                var backFocused by remember { mutableStateOf(false) }
                Box(
                    contentAlignment = Alignment.Center,
                    modifier = Modifier
                        // The arrow itself, not its round focus space, lines up with the page's edge.
                        .offset(x = (-10).dp)
                        .pbFocusRing(backFocused, CircleShape, 1.1f)
                        .pbClick({ backFocused = it }, onBack)
                        .size(48.dp)
                        .background(if (backFocused) PbColors.focusSoft else Color.Transparent, CircleShape),
                ) { Icon(Icons.AutoMirrored.Rounded.ArrowBack, "Back", tint = PbColors.text, modifier = Modifier.size(28.dp)) }
                BasicText(state.title, style = PbType.hero.copy(fontSize = 44.sp, lineHeight = 48.sp))
            }
            // Its line is kept while loading, so nothing jumps when it fills in.
            BasicText(if (state.loading) "" else counts, style = PbType.meta, modifier = Modifier.padding(start = 49.dp).height(22.dp))
            Spacer(Modifier.height(10.dp))
            Row(verticalAlignment = Alignment.CenterVertically) {
                // The words, not the tabs' focus space, line up with the page's edges.
                Row(Modifier.offset(x = (-14).dp)) {
                    PbTab("All", kind == null, Modifier.focusRequester(tabs[0])) { kind = null }
                    PbTab("Movies", kind == "MOVIE", Modifier.focusRequester(tabs[1])) { kind = "MOVIE" }
                    PbTab("Series", kind == "SERIES", Modifier.focusRequester(tabs[2])) { kind = "SERIES" }
                }
                Spacer(Modifier.weight(1f))
                Row(Modifier.offset(x = 20.dp)) {
                    PbTab("Recently added", !az) { az = false }
                    PbTab("A–Z", az) { az = true }
                }
            }
        }
        BoxWithConstraints(Modifier.fillMaxWidth().weight(1f)) {
            val width = maxWidth - gutter * 2
            val columns = ((width + gap) / (PbSize.posterWidthTv + gap)).toInt().coerceAtLeast(3)
            val cell = (width - gap * (columns - 1)) / columns
            when {
                state.loading -> PbSpinner(Modifier.align(Alignment.Center))
                all.isEmpty() -> BasicText(
                    state.emptyMessage,
                    style = PbType.body.copy(color = PbColors.textMuted, textAlign = TextAlign.Center),
                    modifier = Modifier.align(Alignment.Center).padding(horizontal = 96.dp),
                )
                else -> LazyVerticalGrid(
                    columns = GridCells.Fixed(columns),
                    state = grid,
                    contentPadding = PaddingValues(start = gutter, end = gutter, top = 16.dp, bottom = 32.dp),
                    horizontalArrangement = Arrangement.spacedBy(gap),
                    verticalArrangement = Arrangement.spacedBy(gap + 4.dp),
                    modifier = Modifier.fillMaxSize().focusRequester(titles).focusRestorer(),
                ) {
                    if (started.isNotEmpty()) {
                        item(key = "started", span = { GridItemSpan(maxLineSpan) }, contentType = "row") {
                            Column {
                                BasicText("Keep watching", style = PbType.h2)
                                CompositionLocalProvider(LocalBringIntoViewSpec provides RowScroll) {
                                    LazyRow(
                                        contentPadding = PaddingValues(vertical = 14.dp),
                                        horizontalArrangement = Arrangement.spacedBy(gap),
                                    ) {
                                        items(started, key = { it.id }) { item ->
                                            WideCard(item, PbSize.wideCardWidthTv, { onOpen(item) })
                                        }
                                    }
                                }
                            }
                        }
                    }
                    itemsIndexed(shown, key = { _, it -> it.id }, contentType = { _, _ -> "poster" }) { _, item ->
                        PosterCard(item, cell, { onOpen(item) })
                    }
                }
            }
        }
    }
}
