package dev.turbinebmw.tj

import android.graphics.ColorMatrix
import android.graphics.ColorMatrixColorFilter
import android.graphics.RenderEffect
import android.graphics.Shader
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.asComposeRenderEffect
import androidx.compose.ui.graphics.drawscope.clipRect
import androidx.compose.ui.graphics.drawscope.translate
import androidx.compose.ui.graphics.layer.GraphicsLayer
import androidx.compose.ui.graphics.layer.drawLayer
import androidx.compose.ui.graphics.rememberGraphicsLayer
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.layout.positionInWindow
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.toSize

/** A page as it was last drawn, so the bars over it can draw the part behind them again, blurred. */
class Backdrop(internal val layer: GraphicsLayer) {
    internal var place by mutableStateOf(Rect.Zero)
}

@Composable
fun rememberBackdrop(): Backdrop {
    val layer = rememberGraphicsLayer()
    return remember(layer) { Backdrop(layer) }
}

/** Marks the page that shows through the [glass] bars. */
@Composable
fun Modifier.backdrop(b: Backdrop): Modifier {
    val page = MaterialTheme.colorScheme.surface
    return onGloballyPositioned { b.place = Rect(it.positionInWindow(), it.size.toSize()) }.drawWithContent {
        b.layer.record {
            drawRect(page)
            this@drawWithContent.drawContent()
        }
        drawLayer(b.layer)
    }
}

/** Frosted glass in the wallpaper's colors over [b], with a hairline on the side facing the page. */
@Composable
fun Modifier.glass(b: Backdrop, lineOnTop: Boolean): Modifier {
    val blur = rememberGraphicsLayer()
    val tint = MaterialTheme.colorScheme.surfaceContainer.copy(alpha = 0.6f)
    val line = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.6f)
    val radius = with(LocalDensity.current) { 24.dp.toPx() }
    val effect = remember(radius) {
        // Blurring greys colors out; the saturation puts them back.
        val vivid = ColorMatrixColorFilter(ColorMatrix().apply { setSaturation(1.6f) })
        RenderEffect.createColorFilterEffect(vivid, RenderEffect.createBlurEffect(radius, radius, Shader.TileMode.CLAMP))
            .asComposeRenderEffect()
    }
    var here by remember { mutableStateOf(Offset.Zero) }
    return onGloballyPositioned { here = it.positionInWindow() }.drawBehind {
        if (size.minDimension <= 0f) return@drawBehind
        val page = b.place.translate(-here)
        // Past the bar's edges, so what lies just outside glows into it, but no further than the
        // page: beyond it is nothing, which would fade the blur out along the screen's edge.
        val area = Rect(Offset.Zero, size).inflate(radius * 2).intersect(page)
        if (!area.isEmpty) {
            val corner = IntOffset(area.left.toInt(), area.top.toInt())
            blur.renderEffect = effect
            blur.topLeft = corner
            blur.record(size = IntSize(area.width.toInt(), area.height.toInt())) {
                translate(page.left - corner.x, page.top - corner.y) { drawLayer(b.layer) }
            }
            clipRect { drawLayer(blur) }
        }
        drawRect(tint)
        val thin = 0.5.dp.toPx().coerceAtLeast(1f)
        drawRect(line, Offset(0f, if (lineOnTop) 0f else size.height - thin), Size(size.width, thin))
    }
}
