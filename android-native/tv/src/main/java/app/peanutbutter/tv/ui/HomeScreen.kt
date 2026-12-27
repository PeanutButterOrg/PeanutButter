package app.peanutbutter.tv.ui

import androidx.compose.animation.Crossfade
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.LocalBringIntoViewSpec
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicText
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.KeyboardArrowRight
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.Check
import androidx.compose.material.icons.rounded.Favorite
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.rounded.Person
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.VideoLibrary
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusProperties
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.focusRestorer
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.tv.material3.Icon
import app.peanutbutter.core.HomeLayout
import app.peanutbutter.core.HomeSections
import app.peanutbutter.core.HomeShelf
import app.peanutbutter.core.ShelfStyle
import app.peanutbutter.core.TitleItem
import app.peanutbutter.tv.ui.compose.PbTab
import app.peanutbutter.tv.ui.compose.pbHeaderShade
import app.peanutbutter.tv.ui.compose.MetaRow
import app.peanutbutter.tv.ui.compose.NoScroll
import app.peanutbutter.tv.ui.compose.RowScroll
import app.peanutbutter.tv.ui.compose.PbButton
import app.peanutbutter.tv.ui.compose.PbColors
import app.peanutbutter.tv.ui.compose.PbFitTitle
import app.peanutbutter.tv.ui.compose.PbImage
import app.peanutbutter.tv.ui.compose.PbLogo
import app.peanutbutter.tv.ui.compose.PbRadius
import app.peanutbutter.tv.ui.compose.PbSize
import app.peanutbutter.tv.ui.compose.PbSpinner
import app.peanutbutter.tv.ui.compose.PbSpace
import app.peanutbutter.tv.ui.compose.PbType
import app.peanutbutter.tv.ui.compose.PosterCard
import app.peanutbutter.tv.ui.compose.Top10Tile
import app.peanutbutter.tv.ui.compose.WideCard
import app.peanutbutter.tv.ui.compose.pbClick
import app.peanutbutter.tv.ui.compose.pbDrawScale
import androidx.compose.ui.graphics.graphicsLayer
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** What the home screen shows; [MainActivity] loads it. */
class HomeState {
    var section by mutableStateOf(HomeSections.HOME)
    var layout by mutableStateOf<HomeLayout?>(null)
    var loading by mutableStateOf(true)
    /** The screen is in front (the hero only turns then). */
    var active by mutableStateOf(true)
    /** My List taps not yet in the feed (title id -> on the list). */
    val listed = mutableStateMapOf<String, Boolean>()
    /** Set when the top bar holds focus (Back then asks to exit). */
    var inTopBar by mutableStateOf(false)
    /** Bumped by Back: scroll to the top and focus the section's tab. */
    var toTop by mutableIntStateOf(0)
}

interface HomeActions {
    fun select(section: String)
    fun openDetails(item: TitleItem, play: Boolean = false)
    fun openShelf(shelf: HomeShelf)
    fun openExplore()
    fun openSearch()
    fun openFavourites()
    fun openWatched()
    fun openSettings()
    fun setOnList(item: TitleItem, on: Boolean, done: (Boolean) -> Unit)
}

private val gutter = PbSpace.gutterTv
private val posterWidth = PbSize.posterWidthTv
private val gap = 16.dp

/** Flutter's TV home: fixed top bar over the hero carousel and shelves. */
@OptIn(ExperimentalFoundationApi::class)
@Composable
fun HomeScreen(state: HomeState, actions: HomeActions) {
    val list = rememberLazyListState()
    val scope = rememberCoroutineScope()
    val topBarPx = with(LocalDensity.current) { PbSize.topBarHeightTv.roundToPx() }
    val tabs = remember { List(3) { FocusRequester() } }
    val play = remember { FocusRequester() }
    var moving by remember { mutableStateOf<kotlinx.coroutines.Job?>(null) }
    var focusedOnce by remember { mutableStateOf(false) }

    // Back: up to the section's tab, the rows staying where they are; Down
    // carries on from the card you left.
    LaunchedEffect(state.toTop) {
        if (state.toTop > 0) tabs[tabIndex(state.section)].requestFocus()
    }
    // Another section starts at its top.
    var shownSection by remember { mutableStateOf(state.section) }
    LaunchedEffect(state.section) {
        if (shownSection != state.section) {
            shownSection = state.section
            list.scrollToItem(0)
        }
    }

    Box(Modifier.fillMaxSize().background(PbColors.ground)) {
        val layout = state.layout
        val nav = remember(state.section) { RowNav() }
        val shelfOffset = if (layout?.hero.isNullOrEmpty()) 0 else 1
        val shelves = remember(layout) { layout?.shelves.orEmpty().filter { it.items.isNotEmpty() } }
        nav.moveTo = { spot ->
            nav.pending = spot
            nav.last = spot
            moving?.cancel()
            moving = scope.launch {
                fun focus() = runCatching {
                    when {
                        spot.row < 0 -> play.requestFocus()
                        spot.onArrow -> nav.arrow(spot.row).requestFocus()
                        else -> nav.cards(spot.row).requestFocus()
                    }
                }.isSuccess
                val index = if (spot.row < 0) 0 else spot.row + shelfOffset
                val scroll = launch {
                    if (spot.row < 0) list.animateScrollToItem(0)
                    else list.animateScrollToItem(index, -topBarPx)
                }
                // Focus moves at once when the row is on screen (one frame lets
                // a pending arrow become focusable); the scroll runs alongside.
                // An off-screen row is only laid out once the scroll brings it in.
                withFrameNanos { }
                val laidOut = list.layoutInfo.visibleItemsInfo.any { it.index == index }
                if (!laidOut || !focus()) {
                    scroll.join()
                    withFrameNanos { }
                    focus()
                }
                withFrameNanos { }
                nav.pending = null
            }
        }
        // Vertical scrolling is ours (a focused row's name sits under the top
        // bar); rows keep the focused card about 42% in, like the desktop TV build.
        CompositionLocalProvider(LocalBringIntoViewSpec provides NoScroll) {
            LazyColumn(state = list, modifier = Modifier.fillMaxSize()) {
                if (layout != null && layout.hero.isNotEmpty()) {
                    item(key = "hero-${state.section}", contentType = "hero") {
                        Hero(
                            state, layout, actions, play, tabs[tabIndex(state.section)],
                            onFocus = {
                                if (it) {
                                    nav.last = Spot(-1, onArrow = false)
                                    if (nav.pending == null) scope.launch { list.animateScrollToItem(0) }
                                }
                            },
                            onDown = { if (shelves.isNotEmpty()) nav.moveTo(Spot(0, onArrow = true)) },
                        )
                    }
                }
                itemsIndexed(
                    shelves,
                    key = { _, s -> "${state.section}-${s.title}" },
                    contentType = { _, s -> s.style },
                ) { i, shelf ->
                    Shelf(
                        shelf, actions, nav,
                        row = i,
                        lastRow = shelves.lastIndex,
                        hasHero = shelfOffset == 1,
                    ) { focused ->
                        if (focused) {
                            nav.last = Spot(i, onArrow = false)
                            // A D-pad move is already scrolling the row in; one scroll is enough.
                            if (nav.pending == null) scope.launch { list.animateScrollToItem(i + shelfOffset, -topBarPx) }
                        }
                    }
                }
                item { Spacer(Modifier.height(64.dp)) }
            }
        }
        // Derived, so scrolling redraws the bar only when it turns on or off
        // (read directly, every scrolled pixel rebuilt the whole screen).
        val scrolled by remember { derivedStateOf { list.firstVisibleItemIndex > 0 || list.firstVisibleItemScrollOffset > 120 } }
        TopBar(state, actions, tabs, { scrolled }) {
            when {
                nav.last.row >= 0 && nav.last.row <= shelves.lastIndex -> nav.moveTo(nav.last)
                shelfOffset == 1 -> nav.moveTo(Spot(-1, onArrow = false))
                shelves.isNotEmpty() -> nav.moveTo(Spot(0, onArrow = false))
            }
        }
        if (state.loading) {
            Box(
                Modifier.fillMaxSize().padding(top = PbSize.topBarHeightTv).background(PbColors.ground),
                contentAlignment = Alignment.Center,
            ) { PbSpinner() }
        }
    }

    LaunchedEffect(state.layout) {
        if (!focusedOnce && state.layout?.hero?.isNotEmpty() == true) {
            focusedOnce = true
            delay(50)
            runCatching { play.requestFocus() }
        }
    }
}

private fun tabIndex(section: String) = when (section) {
    "MOVIE" -> 1
    "SERIES" -> 2
    else -> 0
}


// ---- Top bar --------------------------------------------------------------

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun TopBar(
    state: HomeState,
    actions: HomeActions,
    tabs: List<FocusRequester>,
    scrolled: () -> Boolean,
    onDown: () -> Unit,
) {
    val toContent = Modifier
    val scrim = animateFloatAsState(if (scrolled()) 1f else 0f, tween(180), label = "scrim")
    Row(
        verticalAlignment = Alignment.CenterVertically,
        modifier = Modifier
            .fillMaxWidth()
            .height(PbSize.topBarHeightTv)
            .pbHeaderShade { scrim.value }
            .onFocusChanged { state.inTopBar = it.hasFocus }
            // The bar floats over the rows, so Down is routed: geometric search from it found nothing.
            .onPreviewKeyEvent { e ->
                if (e.key != Key.DirectionDown) return@onPreviewKeyEvent false
                if (e.type == KeyEventType.KeyDown) onDown()
                true
            }
            .focusRestorer { tabs[tabIndex(state.section)] }
            .padding(horizontal = gutter),
    ) {
        PbLogo()
        Spacer(Modifier.width(36.dp))
        PbTab("Home", state.section == HomeSections.HOME, toContent.focusRequester(tabs[0])) { actions.select(HomeSections.HOME) }
        PbTab("Movies", state.section == "MOVIE", toContent.focusRequester(tabs[1])) { actions.select("MOVIE") }
        PbTab("Series", state.section == "SERIES", toContent.focusRequester(tabs[2])) { actions.select("SERIES") }
        PbTab("Explore", false, toContent) { actions.openExplore() }
        Spacer(Modifier.weight(1f))
        HeaderIcon(Icons.Rounded.Favorite, toContent, tint = PbColors.primary) { actions.openFavourites() }
        HeaderIcon(Icons.Rounded.VideoLibrary, toContent) { actions.openWatched() }
        HeaderIcon(Icons.Rounded.Search, toContent) { actions.openSearch() }
        Spacer(Modifier.width(12.dp))
        DeviceSquare(toContent) { actions.openSettings() }
    }
}


@Composable
private fun HeaderIcon(icon: ImageVector, modifier: Modifier, tint: Color = PbColors.text, onClick: () -> Unit) {
    var focused by remember { mutableStateOf(false) }
    val scale = animateFloatAsState(if (focused) 1.1f else 1f, tween(120), label = "icon")
    Box(
        contentAlignment = Alignment.Center,
        modifier = modifier
            .graphicsLayer()
            .pbDrawScale { scale.value }
            .size(48.dp)
            .pbClick({ focused = it }, onClick)
            .background(if (focused) PbColors.focus.copy(alpha = 0.22f) else Color.Transparent, CircleShape)
            .border(if (focused) 2.dp else 0.dp, if (focused) PbColors.focus else Color.Transparent, CircleShape),
    ) {
        Icon(icon, null, tint = tint, modifier = Modifier.size(28.dp))
    }
}

/** The device square: opens Settings. */
@Composable
private fun DeviceSquare(modifier: Modifier, onClick: () -> Unit) {
    var focused by remember { mutableStateOf(false) }
    val shape = RoundedCornerShape(9.dp)
    val scale = animateFloatAsState(if (focused) 1.1f else 1f, tween(120), label = "square")
    Box(
        contentAlignment = Alignment.Center,
        modifier = modifier
            .graphicsLayer()
            .pbDrawScale { scale.value }
            .size(38.dp)
            .pbClick({ focused = it }, onClick)
            .background(Brush.linearGradient(listOf(Color(0xFFF0BC72), PbColors.primary)), shape)
            .border(if (focused) PbSize.focusRing else 0.dp, if (focused) PbColors.focus else Color.Transparent, shape),
    ) {
        Icon(Icons.Rounded.Person, null, tint = PbColors.onPrimary, modifier = Modifier.size(24.dp))
    }
}

// ---- Hero -----------------------------------------------------------------

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun Hero(
    state: HomeState,
    layout: HomeLayout,
    actions: HomeActions,
    play: FocusRequester,
    tab: FocusRequester,
    onFocus: (Boolean) -> Unit,
    /** Down from the buttons: the first row's arrow. */
    onDown: () -> Unit,
) {
    var index by remember(layout) { mutableIntStateOf(0) }
    var touched by remember { mutableIntStateOf(0) }
    val items = layout.hero
    val item = items[index % items.size]
    // A new slide every 8 s; moving between the buttons gives it a fresh 8 s.
    LaunchedEffect(layout, index, touched, state.active) {
        if (!state.active || items.size < 2) return@LaunchedEffect
        delay(8_000)
        index = (index + 1) % items.size
    }
    val heroHeight = heroHeight()
    val screenWidth = androidx.compose.ui.platform.LocalConfiguration.current.screenWidthDp.dp
    Box(Modifier.fillMaxWidth().height(heroHeight)) {
            Crossfade(item, animationSpec = tween(900), label = "hero") { slide ->
                PbImage(
                    slide.backdropUrl?.takeIf { it.isNotBlank() } ?: slide.posterUrl,
                    Modifier.fillMaxSize(),
                    widthDp = screenWidth,
                    heightDp = heroHeight,
                    alignment = Alignment.TopCenter,
                )
            }
            Box(
                Modifier.fillMaxSize().background(
                    Brush.horizontalGradient(
                        0f to Color(0xF50E0E12), 0.22f to Color(0xE60E0E12),
                        0.48f to Color(0x990E0E12), 0.72f to Color(0x000E0E12),
                    ),
                ),
            )
            Box(
                Modifier.fillMaxSize().background(
                    Brush.verticalGradient(
                        0.4f to Color.Transparent, 0.62f to Color(0x000E0E12),
                        0.82f to Color(0x660E0E12), 1f to PbColors.ground,
                    ),
                ),
            )
            Column(
                Modifier
                    .align(Alignment.BottomStart)
                    .padding(start = gutter, bottom = 36.dp)
                    .width(560.dp),
            ) {
                Crossfade(item, animationSpec = tween(450), label = "copy") { slide ->
                    val eyebrow = layout.eyebrows.getOrNull(items.indexOf(slide)) ?: "Trending now"
                    HeroCopy(slide, eyebrow)
                }
                Spacer(Modifier.height(4.dp))
                val onList = state.listed[item.id] ?: UserStateEdits.apply(item).favorite
                Row(
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                    modifier = Modifier
                        .focusProperties { up = tab }
                        .focusRestorer { play }
                        .onPreviewKeyEvent { e ->
                            if (e.type == KeyEventType.KeyDown && e.key == Key.DirectionDown) {
                                onDown()
                                true
                            } else {
                                false
                            }
                        },
                ) {
                    val focus: (Boolean) -> Unit = { if (it) touched++; onFocus(it) }
                    PbButton("Play", Icons.Rounded.PlayArrow, primary = true, onClick = { actions.openDetails(item, play = true) },
                        modifier = Modifier.focusRequester(play), onFocus = focus)
                    PbButton("My List", if (onList) Icons.Rounded.Check else Icons.Rounded.Add, primary = false,
                        onClick = {
                            val next = !onList
                            state.listed[item.id] = next
                            actions.setOnList(item, next) { ok -> if (!ok) state.listed[item.id] = !next }
                        },
                        onFocus = focus)
                    PbButton("More info", Icons.Outlined.Info, primary = false, onClick = { actions.openDetails(item) }, onFocus = focus)
                }
                Spacer(Modifier.height(8.dp))
            }
    }
}

/** Flutter HeroBannerFrame on TV: 58% of the screen, 460–620. */
@Composable
private fun heroHeight(): Dp {
    val h = androidx.compose.ui.platform.LocalConfiguration.current.screenHeightDp
    return (h * 0.58f).coerceIn(460f, 620f).dp
}

@Composable
private fun HeroCopy(item: TitleItem, eyebrow: String) {
    Column {
        BasicText(
            eyebrow.uppercase(),
            style = PbType.label.copy(color = PbColors.primary, letterSpacing = 1.1.sp),
        )
        PbFitTitle(item.displayTitle, PbType.hero.copy(letterSpacing = (-1).sp))
        Spacer(Modifier.height(2.dp))
        Box(Modifier.height(28.dp), contentAlignment = Alignment.CenterStart) { MetaRow(item) }
        Spacer(Modifier.height(10.dp))
        // Eyebrow, title and facts sit tight so the synopsis gets a third line.
        BasicText(
            item.synopsis.orEmpty(),
            maxLines = 3,
            overflow = TextOverflow.Ellipsis,
            style = PbType.body.copy(color = Color(0xFFD6DAE3), lineHeight = 23.sp),
            modifier = Modifier.height(71.dp),
        )
        Spacer(Modifier.height(12.dp))
    }
}

// ---- Shelves --------------------------------------------------------------

/** Where the remote can land on Home: a row's arrow or its cards; row -1 is the hero. */
private data class Spot(val row: Int, val onArrow: Boolean)

/**
 * Up and Down on Home, as on the desktop's TV build: hero → row 1's arrow
 * → row 1's cards → row 2's arrow → … and back up the same way.
 */
private class RowNav {
    private val arrows = mutableMapOf<Int, FocusRequester>()
    private val rows = mutableMapOf<Int, FocusRequester>()
    fun arrow(row: Int) = arrows.getOrPut(row) { FocusRequester() }
    fun cards(row: Int) = rows.getOrPut(row) { FocusRequester() }
    /** Where focus is moving (that row's arrow may take focus while it arrives). */
    var pending by mutableStateOf<Spot?>(null)
    /** Where the remote last was, so Down from the top bar goes back there. */
    var last = Spot(-1, onArrow = false)
    /** Scrolls the row in (it may not be laid out yet), then focuses the spot. */
    var moveTo: (Spot) -> Unit = {}
}

@OptIn(ExperimentalFoundationApi::class, ExperimentalComposeUiApi::class)
@Composable
private fun Shelf(
    shelf: HomeShelf,
    actions: HomeActions,
    nav: RowNav,
    row: Int,
    lastRow: Int,
    hasHero: Boolean,
    onFocus: (Boolean) -> Unit,
) {
    var rowFocused by remember { mutableStateOf(false) }
    fun handle(e: androidx.compose.ui.input.key.KeyEvent, fromArrow: Boolean): Boolean {
        if (e.type != KeyEventType.KeyDown) return false
        val target = when (e.key) {
            // Arrow: Up to the row above's cards (or the hero); cards: Up to their arrow.
            Key.DirectionUp -> when {
                !fromArrow -> Spot(row, onArrow = true)
                row > 0 -> Spot(row - 1, onArrow = false)
                hasHero -> Spot(-1, onArrow = false)
                else -> return false
            }
            // Arrow: Down into its cards; cards: Down to the next row's arrow.
            Key.DirectionDown -> when {
                fromArrow -> Spot(row, onArrow = false)
                row < lastRow -> Spot(row + 1, onArrow = true)
                else -> return true
            }
            else -> return false
        }
        nav.moveTo(target)
        return true
    }
    Column(
        Modifier
            .padding(top = 10.dp)
            .onFocusChanged {
                rowFocused = it.hasFocus
                onFocus(it.hasFocus)
            },
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            modifier = Modifier.padding(start = gutter, end = gutter),
        ) {
            BasicText(shelf.title, style = PbType.h2)
            Spacer(Modifier.width(4.dp))
            RowArrow(
                reachable = { rowFocused || nav.pending == Spot(row, onArrow = true) },
                modifier = Modifier
                    .focusRequester(nav.arrow(row))
                    .focusProperties {
                        left = FocusRequester.Cancel
                        right = nav.cards(row)
                    }
                    .onPreviewKeyEvent { handle(it, fromArrow = true) },
            ) { actions.openShelf(shelf) }
        }
        val items = remember(shelf) { shelf.items.take(18) }
        val first = remember { FocusRequester() }
        CompositionLocalProvider(LocalBringIntoViewSpec provides RowScroll) {
            LazyRow(
                contentPadding = PaddingValues(horizontal = gutter, vertical = 14.dp),
                horizontalArrangement = Arrangement.spacedBy(if (shelf.style == ShelfStyle.TOP10) gap * 0.6f else gap),
                modifier = Modifier
                    .focusRequester(nav.cards(row))
                    .focusRestorer { first }
                    .onPreviewKeyEvent { handle(it, fromArrow = false) },
            ) {
                itemsIndexed(items, key = { _, it -> it.id }) { i, item ->
                    val mod = if (i == 0) Modifier.focusRequester(first) else Modifier
                    Box(mod) {
                        when (shelf.style) {
                            ShelfStyle.TOP10 -> Top10Tile(i + 1, item, posterWidth, { actions.openDetails(item) })
                            ShelfStyle.WIDE -> WideCard(item, PbSize.wideCardWidthTv, { actions.openDetails(item) })
                            ShelfStyle.POSTER -> PosterCard(item, posterWidth, { actions.openDetails(item) })
                        }
                    }
                }
            }
        }
    }
}

/** The arrow right after a row's name: opens the whole list. */
@Composable
private fun RowArrow(reachable: () -> Boolean, modifier: Modifier = Modifier, onClick: () -> Unit) {
    var focused by remember { mutableStateOf(false) }
    Box(
        contentAlignment = Alignment.Center,
        modifier = modifier
            .focusProperties { canFocus = focused || reachable() }
            .pbClick({ focused = it }, onClick)
            .size(34.dp)
            .background(if (focused) PbColors.focusSoft else Color.Transparent, CircleShape)
            .border(2.dp, if (focused) PbColors.focus else Color.Transparent, CircleShape),
    ) {
        Icon(
            Icons.AutoMirrored.Rounded.KeyboardArrowRight, "See all",
            tint = if (focused) PbColors.text else PbColors.textMuted,
            modifier = Modifier.size(28.dp),
        )
    }
}
