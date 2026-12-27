package dev.sentinel.agent

import android.graphics.Rect
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.os.IBinder
import android.view.Surface

/** Size of a display in its current orientation. */
data class DisplaySize(val width: Int, val height: Int)

/** What we need to know about one display. */
data class DisplayDetails(
    val id: Int,
    val name: String,
    val size: DisplaySize,
    /** `android.view.Display.FLAG_*`. */
    val flags: Int,
    val layerStack: Int,
    /** e.g. `local:4630946441858561667` for a built-in screen; the number is its physical id. */
    val uniqueId: String,
    /** `android.view.Display.STATE_*` (1 off, 2 on, …). */
    val state: Int,
)

object Displays {
    // Talk to the display service directly. The client-side DisplayManagerGlobal wrapper runs
    // vendor hooks (e.g. Samsung's CompatSandbox) that expect a real app and crash here.
    private val displayService: Any by lazy {
        val binder = Class.forName("android.os.ServiceManager").getMethod("getService", String::class.java)
            .invoke(null, "display") as IBinder
        Class.forName("android.hardware.display.IDisplayManager\$Stub")
            .getMethod("asInterface", IBinder::class.java).invoke(null, binder)!!
    }

    /** Details of display [id], or null if there is no such display (any more). */
    fun details(id: Int): DisplayDetails? {
        val info = displayService.javaClass.getMethod("getDisplayInfo", Int::class.javaPrimitiveType)
            .invoke(displayService, id) ?: return null
        val cls = info.javaClass
        fun int(name: String) = runCatching { cls.getField(name).getInt(info) }.getOrDefault(0)
        fun str(name: String) = runCatching { cls.getField(name).get(info) as String? }.getOrNull() ?: ""
        return DisplayDetails(
            id = id,
            name = str("name"),
            size = DisplaySize(int("logicalWidth"), int("logicalHeight")),
            flags = int("flags"),
            layerStack = int("layerStack"),
            uniqueId = str("uniqueId"),
            state = int("state"),
        )
    }

    fun size(id: Int): DisplaySize =
        details(id)?.size ?: throw IllegalStateException("display $id does not exist")

    /** Every display the system knows about. */
    fun all(): List<DisplayDetails> {
        val cls = displayService.javaClass
        // Android 14 added an includeDisabled parameter.
        val ids: IntArray = try {
            cls.getMethod("getDisplayIds", Boolean::class.javaPrimitiveType).invoke(displayService, false) as IntArray
        } catch (_: NoSuchMethodException) {
            cls.getMethod("getDisplayIds").invoke(displayService) as IntArray
        }
        return ids.toList().mapNotNull { details(it) }
    }

    /**
     * Mirror [display] onto [surface] at [width]x[height]. Returns something to release.
     */
    fun mirror(surface: Surface, display: DisplayDetails, width: Int, height: Int): AutoCloseable {
        // Android 14+: a hidden static helper creates a virtual display that auto-mirrors
        // the display with the given id.
        try {
            val method = DisplayManager::class.java.getMethod(
                "createVirtualDisplay",
                String::class.java,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Surface::class.java,
            )
            val virtualDisplay = method.invoke(null, "sentinel", width, height, display.id, surface) as VirtualDisplay
            log("display ${display.id}: virtual display ${width}x$height")
            return AutoCloseable { virtualDisplay.release() }
        } catch (e: Throwable) {
            log("virtual display unavailable (${e.cause ?: e}), trying SurfaceControl")
        }
        return surfaceControlMirror(surface, display, width, height)
    }

    /** Older Android: build a display directly with SurfaceControl's hidden API. */
    private fun surfaceControlMirror(surface: Surface, display: DisplayDetails, width: Int, height: Int): AutoCloseable {
        val sc = Class.forName("android.view.SurfaceControl")
        val token = sc.getMethod("createDisplay", String::class.java, Boolean::class.javaPrimitiveType)
            .invoke(null, "sentinel", false) as IBinder
        sc.getMethod("openTransaction").invoke(null)
        try {
            sc.getMethod("setDisplaySurface", IBinder::class.java, Surface::class.java).invoke(null, token, surface)
            sc.getMethod(
                "setDisplayProjection",
                IBinder::class.java,
                Int::class.javaPrimitiveType,
                Rect::class.java,
                Rect::class.java,
            ).invoke(null, token, 0, Rect(0, 0, display.size.width, display.size.height), Rect(0, 0, width, height))
            // Each display composes its own layer stack; showing that stack shows the display.
            sc.getMethod("setDisplayLayerStack", IBinder::class.java, Int::class.javaPrimitiveType)
                .invoke(null, token, display.layerStack)
        } finally {
            sc.getMethod("closeTransaction").invoke(null)
        }
        log("display ${display.id}: SurfaceControl ${width}x$height")
        return AutoCloseable { sc.getMethod("destroyDisplay", IBinder::class.java).invoke(null, token) }
    }

    /**
     * `mode=displays`: print every display, one per line (tab-separated, no tabs in fields):
     *   DISPLAY | id | name | width | height | flags | state | unique id
     */
    fun list() {
        val out = StringBuilder()
        for (d in all()) {
            val fields = listOf(
                "DISPLAY", d.id.toString(), d.name, d.size.width.toString(), d.size.height.toString(),
                d.flags.toString(), d.state.toString(), d.uniqueId,
            )
            out.append(fields.joinToString("\t") { it.replace('\t', ' ').replace('\n', ' ') }).append('\n')
        }
        print(out)
        System.out.flush()
    }
}
