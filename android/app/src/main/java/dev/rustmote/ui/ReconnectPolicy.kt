package dev.rustmote.ui

/**
 * Deterministic reconnect/backoff state machine for the viewer screen.
 *
 * Delays grow exponentially from [DEFAULT_INITIAL_DELAY_MS] (1s, 2s, 4s, 8s)
 * and cap at [DEFAULT_MAX_DELAY_MS] (15s). At most [maxAttempts] retries are
 * scheduled per outage; once exhausted, scheduling returns null until
 * [start] or [onConnected] resets the outage.
 *
 * [cancel] clears any pending retry and refuses further scheduling until
 * [start] is called again (viewer left/re-entered). Independent of Android
 * framework classes so the logic is unit-testable.
 */
class ReconnectPolicy(
    private val initialDelayMs: Long = DEFAULT_INITIAL_DELAY_MS,
    private val maxDelayMs: Long = DEFAULT_MAX_DELAY_MS,
    val maxAttempts: Int = DEFAULT_MAX_ATTEMPTS,
) {
    private var attempts = 0
    private var stopped = false
    private var pendingDelayMs: Long? = null

    /** Retries scheduled (or started) during the current outage. */
    val attemptsMade: Int
        get() = attempts

    /** True after [cancel]; no retries are scheduled until [start]. */
    val isStopped: Boolean
        get() = stopped

    /** True when a retry delay was handed out and not yet started. */
    val hasPendingRetry: Boolean
        get() = pendingDelayMs != null

    /** True once the attempt budget is used up. */
    val isExhausted: Boolean
        get() = attempts >= maxAttempts

    init {
        require(initialDelayMs > 0L) { "initialDelayMs must be positive" }
        require(maxDelayMs >= initialDelayMs) { "maxDelayMs must be >= initialDelayMs" }
        require(maxAttempts > 0) { "maxAttempts must be positive" }
    }

    /** Begin a fresh viewer session: clears retry state and re-enables scheduling. */
    fun start() {
        attempts = 0
        stopped = false
        pendingDelayMs = null
    }

    /** A session reached CONNECTED: reset backoff, keep any explicit stop. */
    fun onConnected() {
        attempts = 0
        pendingDelayMs = null
    }

    /** Explicit user exit: drop any pending retry and refuse new ones. */
    fun cancel() {
        stopped = true
        pendingDelayMs = null
    }

    /**
     * Schedules the next retry.
     *
     * Returns the backoff delay in milliseconds (attempt 1 uses the initial
     * delay), or null when stopped, exhausted, or a retry is already pending.
     */
    fun scheduleNext(): Long? {
        if (stopped || pendingDelayMs != null || attempts >= maxAttempts) return null
        val delay = delayForAttempt(attempts)
        attempts += 1
        pendingDelayMs = delay
        return delay
    }

    /** The scheduled attempt is now starting; clears the pending marker. */
    fun onAttemptStarted() {
        pendingDelayMs = null
    }

    private fun delayForAttempt(index: Int): Long {
        var delay = initialDelayMs
        var i = 0
        while (i < index && delay < maxDelayMs) {
            delay = (delay * 2).coerceAtMost(maxDelayMs)
            i += 1
        }
        return delay
    }

    companion object {
        const val DEFAULT_INITIAL_DELAY_MS = 1_000L
        const val DEFAULT_MAX_DELAY_MS = 15_000L
        const val DEFAULT_MAX_ATTEMPTS = 5
    }
}
