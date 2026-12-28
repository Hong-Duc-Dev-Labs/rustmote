package dev.rustmote.host

/**
 * Pure single-pointer touch state machine driving `GestureInjector`.
 *
 * Guarantees pinned by JVM tests:
 * - every dispatched gesture carries a monotonic token; stale callbacks from
 *   a replaced/cancelled gesture are ignored;
 * - cancelling or disconnecting always terminates an in-flight
 *   `willContinue = true` stroke with a final `LIFT` stroke (no stuck pointer);
 * - a new touch requested while a cancel/end stroke is still in flight is
 *   queued and only started after the previous stroke has finished.
 */
class TouchStateMachine {
    sealed class Next {
        data class Start(val id: Int, val token: Long) : Next()
        data class Continue(val kind: Kind, val token: Long) : Next()
        object None : Next()
    }

    enum class Kind { MOVE, END, LIFT }

    private enum class Phase { IDLE, ACTIVE, ENDING, CANCELLING }

    private var phase = Phase.IDLE
    private var activeId: Int? = null
    private var pendingBeginId: Int? = null
    private var inFlight = false
    private var finalDispatched = false
    private var movePending = false
    private var token = 0L

    val activeTouchId: Int? get() = activeId
    val currentToken: Long get() = token
    val isIdle: Boolean get() = phase == Phase.IDLE && !inFlight

    fun begin(id: Int): Next {
        if (phase == Phase.ACTIVE && activeId == id) return Next.None
        if (phase == Phase.ACTIVE) {
            // Another pointer went down: lift the active stroke first, then start.
            pendingBeginId = id
            startCancel(dropPending = false)
            return if (inFlight) Next.None else dispatchLift()
        }
        if (phase == Phase.CANCELLING || phase == Phase.ENDING) {
            pendingBeginId = id
            return Next.None
        }
        return start(id)
    }

    fun move(id: Int): Next {
        if (phase != Phase.ACTIVE || activeId != id) return Next.None
        if (inFlight) {
            movePending = true
            return Next.None
        }
        return dispatchContinue(Kind.MOVE)
    }

    fun end(id: Int): Next {
        if (phase != Phase.ACTIVE || activeId != id) return Next.None
        phase = Phase.ENDING
        finalDispatched = false
        if (inFlight) return Next.None
        return dispatchContinue(Kind.END)
    }

    /** Cancel the active touch; `dropPending` also discards a queued next touch (disconnect). */
    fun cancel(dropPending: Boolean): Next {
        if (dropPending) pendingBeginId = null
        if (phase == Phase.IDLE && !inFlight) return Next.None
        if (phase == Phase.CANCELLING) {
            if (dropPending) pendingBeginId = null
            return if (!inFlight && !finalDispatched) dispatchLift() else Next.None
        }
        startCancel(dropPending)
        return if (inFlight) Next.None else dispatchLift()
    }

    fun onGestureDone(doneToken: Long, completed: Boolean): Next {
        if (doneToken != token || !inFlight) return Next.None
        inFlight = false
        if (!completed) {
            // System cancelled the stroke: the pointer is already lifted.
            phase = Phase.IDLE
            activeId = null
            finalDispatched = false
            movePending = false
            return startPending()
        }
        return when (phase) {
            Phase.IDLE -> Next.None
            Phase.ACTIVE ->
                if (movePending) {
                    movePending = false
                    dispatchContinue(Kind.MOVE)
                } else {
                    Next.None
                }
            Phase.ENDING -> {
                if (finalDispatched) {
                    phase = Phase.IDLE
                    activeId = null
                    finalDispatched = false
                    startPending()
                } else {
                    dispatchContinue(Kind.END)
                }
            }
            Phase.CANCELLING -> {
                if (finalDispatched) {
                    finalDispatched = false
                    startPending()
                } else {
                    dispatchLift()
                }
            }
        }
    }

    private fun startCancel(dropPending: Boolean) {
        if (dropPending) pendingBeginId = null
        // If a final stroke is already in flight, its completion lifts the pointer.
        val finalAlreadyInFlight = inFlight && finalDispatched
        phase = Phase.CANCELLING
        activeId = null
        movePending = false
        finalDispatched = finalAlreadyInFlight
    }

    private fun start(id: Int): Next {
        phase = Phase.ACTIVE
        activeId = id
        pendingBeginId = null
        finalDispatched = false
        movePending = false
        inFlight = true
        token += 1
        return Next.Start(id, token)
    }

    private fun startPending(): Next {
        val pending = pendingBeginId
        if (pending == null) {
            phase = Phase.IDLE
            activeId = null
            finalDispatched = false
            return Next.None
        }
        pendingBeginId = null
        return start(pending)
    }

    private fun dispatchContinue(kind: Kind): Next {
        inFlight = true
        token += 1
        finalDispatched = kind != Kind.MOVE
        return Next.Continue(kind, token)
    }

    private fun dispatchLift(): Next {
        inFlight = true
        token += 1
        finalDispatched = true
        return Next.Continue(Kind.LIFT, token)
    }
}
