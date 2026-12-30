package dev.rustmote.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ReconnectPolicyTest {
    @Test
    fun backoffProgressesExponentiallyAndCapsAtMaxDelay() {
        val policy = ReconnectPolicy(initialDelayMs = 1_000L, maxDelayMs = 15_000L, maxAttempts = 7)
        val delays = mutableListOf<Long>()
        repeat(7) {
            val delay = policy.scheduleNext()
            assertNotNull(delay)
            delays += delay!!
            policy.onAttemptStarted()
        }
        assertEquals(listOf(1_000L, 2_000L, 4_000L, 8_000L, 15_000L, 15_000L, 15_000L), delays)
        assertEquals(7, policy.attemptsMade)
        assertTrue(policy.isExhausted)
    }

    @Test
    fun pendingRetryBlocksDuplicateSchedulingUntilAttemptStarts() {
        val policy = ReconnectPolicy()
        assertEquals(1_000L, policy.scheduleNext())
        assertTrue(policy.hasPendingRetry)
        assertNull(policy.scheduleNext())
        assertEquals(1, policy.attemptsMade)
        policy.onAttemptStarted()
        assertFalse(policy.hasPendingRetry)
        assertEquals(2_000L, policy.scheduleNext())
    }

    @Test
    fun connectedResetsBackoffForNextOutage() {
        val policy = ReconnectPolicy()
        assertEquals(1_000L, policy.scheduleNext())
        policy.onAttemptStarted()
        assertEquals(2_000L, policy.scheduleNext())
        policy.onAttemptStarted()
        policy.onConnected()
        assertFalse(policy.hasPendingRetry)
        assertEquals(0, policy.attemptsMade)
        assertEquals(1_000L, policy.scheduleNext())
    }

    @Test
    fun cancelClearsPendingRetryAndPreventsReschedulingUntilStart() {
        val policy = ReconnectPolicy()
        assertEquals(1_000L, policy.scheduleNext())
        policy.cancel()
        assertTrue(policy.isStopped)
        assertFalse(policy.hasPendingRetry)
        assertNull(policy.scheduleNext())
        policy.onConnected()
        assertNull(policy.scheduleNext())
        policy.start()
        assertFalse(policy.isStopped)
        assertEquals(0, policy.attemptsMade)
        assertEquals(1_000L, policy.scheduleNext())
    }

    @Test
    fun attemptLimitStopsRetriesUntilRestart() {
        val policy = ReconnectPolicy(initialDelayMs = 1_000L, maxDelayMs = 15_000L, maxAttempts = 3)
        assertEquals(1_000L, policy.scheduleNext())
        policy.onAttemptStarted()
        assertEquals(2_000L, policy.scheduleNext())
        policy.onAttemptStarted()
        assertEquals(4_000L, policy.scheduleNext())
        policy.onAttemptStarted()
        assertTrue(policy.isExhausted)
        assertNull(policy.scheduleNext())
        assertEquals(3, policy.attemptsMade)
        policy.start()
        assertFalse(policy.isExhausted)
        assertEquals(0, policy.attemptsMade)
        assertEquals(1_000L, policy.scheduleNext())
    }

    @Test
    fun exhaustedPolicyRecoversAfterConnected() {
        val policy = ReconnectPolicy(initialDelayMs = 500L, maxDelayMs = 1_000L, maxAttempts = 2)
        assertEquals(500L, policy.scheduleNext())
        policy.onAttemptStarted()
        assertEquals(1_000L, policy.scheduleNext())
        policy.onAttemptStarted()
        assertNull(policy.scheduleNext())
        policy.onConnected()
        assertEquals(0, policy.attemptsMade)
        assertFalse(policy.isExhausted)
        assertEquals(500L, policy.scheduleNext())
    }
}
