package com.silkwarp.v5

import android.content.Context
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import kotlin.math.abs

/**
 * Hardware-accelerated remote desktop SurfaceView supporting both:
 * 1. Direct Touch / Stylus mode (multi-touch + pressure via `TouchEvent`), and
 * 2. Virtual Trackpad mode (1-finger relative cursor, 1-finger tap left click,
 *    2-finger tap right click, 2-finger scroll).
 */
class RemoteTouchSurfaceView(
    context: Context,
    private val nativeClient: SilkWarpNative,
    private val decoder: MediaCodecSurfaceDecoder,
) : SurfaceView(context), SurfaceHolder.Callback {

    enum class InputMode { DIRECT_TOUCH, VIRTUAL_TRACKPAD }

    var inputMode: InputMode = InputMode.VIRTUAL_TRACKPAD

    private var lastX = 0f
    private var lastY = 0f
    private var downTimeMs = 0L
    private var movedDist = 0f
    private var maxPointersInGesture = 0

    init {
        holder.addCallback(this)
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        decoder.attachSurface(holder.surface)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        decoder.attachSurface(holder.surface)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        decoder.attachSurface(null)
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (width <= 0 || height <= 0) return false
        return when (inputMode) {
            InputMode.DIRECT_TOUCH -> handleDirectTouch(event)
            InputMode.VIRTUAL_TRACKPAD -> handleTrackpadTouch(event)
        }
    }

    private fun handleDirectTouch(event: MotionEvent): Boolean {
        val actionMasked = event.actionMasked
        val idx = event.actionIndex
        val phase = when (actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> SilkWarpNative.TOUCH_DOWN
            MotionEvent.ACTION_MOVE -> SilkWarpNative.TOUCH_MOVE
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> SilkWarpNative.TOUCH_UP
            MotionEvent.ACTION_CANCEL -> SilkWarpNative.TOUCH_CANCEL
            else -> return true
        }

        if (phase == SilkWarpNative.TOUCH_MOVE) {
            for (i in 0 until event.pointerCount) {
                emitPointer(event, i, phase)
            }
        } else {
            emitPointer(event, idx, phase)
        }
        return true
    }

    private fun emitPointer(event: MotionEvent, index: Int, phase: Int) {
        val nx = ((event.getX(index) / width).coerceIn(0f, 1f) * 65535f).toInt()
        val ny = ((event.getY(index) / height).coerceIn(0f, 1f) * 65535f).toInt()
        val pressure = (event.getPressure(index).coerceIn(0f, 1f) * 65535f).toInt()
        nativeClient.sendTouch(event.getPointerId(index) and 0xFF, phase, nx, ny, pressure)
    }

    private fun handleTrackpadTouch(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                lastX = event.x
                lastY = event.y
                downTimeMs = System.currentTimeMillis()
                movedDist = 0f
                maxPointersInGesture = 1
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                maxPointersInGesture = maxOf(maxPointersInGesture, event.pointerCount)
                lastX = event.x
                lastY = event.y
            }
            MotionEvent.ACTION_MOVE -> {
                val dx = event.x - lastX
                val dy = event.y - lastY
                lastX = event.x
                lastY = event.y
                movedDist += abs(dx) + abs(dy)
                if (event.pointerCount >= 2) {
                    nativeClient.sendMouseWheel(0, (dy * 4f).toInt())
                } else {
                    nativeClient.sendMouseRel((dx * 1.35f).toInt(), (dy * 1.35f).toInt())
                }
            }
            MotionEvent.ACTION_UP -> {
                val elapsed = System.currentTimeMillis() - downTimeMs
                if (elapsed < 260L && movedDist < 22f) {
                    val btn = if (maxPointersInGesture >= 2) 1 else 0
                    nativeClient.sendMouseButton(btn, true)
                    nativeClient.sendMouseButton(btn, false)
                }
            }
        }
        return true
    }
}
