package dev.rustmote.host

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class TouchStateMachineTest {
    private fun TouchStateMachine.Next.token(): Long = when (this) {
        is TouchStateMachine.Next.Start -> token
        is TouchStateMachine.Next.Continue -> token
        TouchStateMachine.Next.None -> 0L
    }

    @Test
    fun staleGestureCallbacksAreIgnored() {
        val sm = TouchStateMachine()
        val start = sm.begin(1) as TouchStateMachine.Next.Start
        assertEquals(1, start.id)
        // Cancel in flight, then lift on completion.
        assertEquals(TouchStateMachine.Next.None, sm.cancel(dropPending = false))
        val lift = sm.onGestureDone(start.token, true) as TouchStateMachine.Next.Continue
        assertEquals(TouchStateMachine.Kind.LIFT, lift.kind)
        // Stale callback from the original stroke must not disturb the lift.
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(start.token, true))
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(lift.token, true))
        assertTrue(sm.isIdle)
        assertNull(sm.activeTouchId)
    }

    @Test
    fun moveDuringInFlightCoalescesToLatestPoint() {
        val sm = TouchStateMachine()
        val start = sm.begin(5) as TouchStateMachine.Next.Start
        assertEquals(TouchStateMachine.Next.None, sm.move(5))
        assertEquals(TouchStateMachine.Next.None, sm.move(5))
        val move = sm.onGestureDone(start.token, true) as TouchStateMachine.Next.Continue
        assertEquals(TouchStateMachine.Kind.MOVE, move.kind)
        // Only one coalesced move was dispatched, not a queue.
        assertEquals(TouchStateMachine.Next.None, sm.move(999))
        val nothing = sm.onGestureDone(move.token, true)
        assertEquals(TouchStateMachine.Next.None, nothing)
    }

    @Test
    fun endWaitsForInFlightStrokeThenDispatchesFinal() {
        val sm = TouchStateMachine()
        val start = sm.begin(2) as TouchStateMachine.Next.Start
        assertEquals(TouchStateMachine.Next.None, sm.end(2))
        val end = sm.onGestureDone(start.token, true) as TouchStateMachine.Next.Continue
        assertEquals(TouchStateMachine.Kind.END, end.kind)
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(end.token, true))
        assertTrue(sm.isIdle)
    }

    @Test
    fun cancelAlwaysLiftsInFlightWillContinueStroke() {
        val sm = TouchStateMachine()
        val start = sm.begin(0) as TouchStateMachine.Next.Start
        // Pointer held down between gestures (previous completion done).
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(start.token, true))
        var touched = sm.begin(3)
        // A second pointer cancels the first: lift is queued as final continuation.
        val lift = touched as TouchStateMachine.Next.Continue
        assertEquals(TouchStateMachine.Kind.LIFT, lift.kind)
        // Callback for old in-flight stroke arriving late is ignored (token mismatch).
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(start.token + 99, true))
        // Lift completion starts the queued touch only after the pointer lifted.
        val nextStart = sm.onGestureDone(lift.token, true) as TouchStateMachine.Next.Start
        assertEquals(3, nextStart.id)
        assertEquals(3, sm.activeTouchId)
    }

    @Test
    fun disconnectCancelsActiveTouchAndDropsQueuedBegin() {
        val sm = TouchStateMachine()
        val start = sm.begin(1) as TouchStateMachine.Next.Start
        // New touch while first is in flight gets queued.
        assertEquals(TouchStateMachine.Next.None, sm.begin(2))
        val cancel = sm.cancel(dropPending = true)
        assertEquals(TouchStateMachine.Next.None, cancel)
        val lift = sm.onGestureDone(start.token, true) as TouchStateMachine.Next.Continue
        assertEquals(TouchStateMachine.Kind.LIFT, lift.kind)
        // Disconnect dropped the queued touch: lift completion must go idle.
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(lift.token, true))
        assertTrue(sm.isIdle)
        assertNull(sm.activeTouchId)
    }

    @Test
    fun cancelAfterEndFinalInFlightDoesNotDispatchSecondLift() {
        val sm = TouchStateMachine()
        val start = sm.begin(1) as TouchStateMachine.Next.Start
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(start.token, true))
        val end = sm.end(1) as TouchStateMachine.Next.Continue
        assertEquals(TouchStateMachine.Kind.END, end.kind)
        // End stroke is in flight when cancel arrives: it already lifts the pointer.
        assertEquals(TouchStateMachine.Next.None, sm.cancel(dropPending = false))
        assertEquals(TouchStateMachine.Next.None, sm.onGestureDone(end.token, true))
        assertTrue(sm.isIdle)
    }

    @Test
    fun zeroOrNonFiniteScrollNeverDispatchesAccidentalTap() {
        assertNull(GesturePlanner.scrollPath(1080, 2400, 0f, 0f))
        assertNull(GesturePlanner.scrollPath(1080, 2400, Float.NaN, 1f))
        assertNull(GesturePlanner.scrollPath(1080, 2400, 0f, Float.POSITIVE_INFINITY))
        val path = GesturePlanner.scrollPath(1080, 2400, 0f, 1f)
        assertNotNull(path)
        assertTrue(path!![1].y < path[0].y)
    }
}
