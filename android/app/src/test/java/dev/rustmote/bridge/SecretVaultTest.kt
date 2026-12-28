package dev.rustmote.bridge

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.Base64
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

class SecretVaultTest {
    private fun newKey(): SecretKey =
        KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()

    private fun vault(
        key: SecretKey,
        map: MutableMap<String, String>,
        writeResult: Boolean = true,
        removeResult: Boolean = true,
    ): SecretVault = SecretVault(
        keyProvider = { key },
        read = { map[it] },
        write = { name, value ->
            if (writeResult) map[name] = value
            writeResult
        },
        remove = { name ->
            if (removeResult) map.remove(name)
            removeResult
        },
    )

    @Test
    fun roundTripsEntriesAndTreatsMissingAsNull() {
        val map = mutableMapOf<String, String>()
        val store = vault(newKey(), map)
        assertNull(store.load("missing"))

        val secret = byteArrayOf(1, 2, 3, 4, 5)
        store.store("entry", secret)
        assertArrayEquals(byteArrayOf(1, 2, 3, 4, 5), store.load("entry"))

        store.delete("entry")
        assertNull(store.load("entry"))
    }

    @Test
    fun storeZeroizesCallerKeyMaterialAndUsesVersionedEnvelope() {
        val map = mutableMapOf<String, String>()
        val store = vault(newKey(), map)
        val keyMaterial = byteArrayOf(9, 8, 7, 6)
        store.store("device", keyMaterial)
        assertTrue("caller buffer must be zeroized", keyMaterial.all { it == 0.toByte() })

        val encoded = map[SecretVault.keyFor("device")]
        assertNotNull(encoded)
        val packed = Base64.getDecoder().decode(encoded!!)
        assertEquals(SecretVault.FORMAT_VERSION, packed[0])
        assertTrue(packed.size > 1 + SecretVault.IV_BYTES)
        assertFalse(map.containsKey("secret:device"))
    }

    @Test
    fun aadBindsCiphertextToItsEntryName() {
        val map = mutableMapOf<String, String>()
        val store = vault(newKey(), map)
        store.store("rustmote/device-ed25519", byteArrayOf(7, 7, 7))
        // Copy the ciphertext into another entry's slot: AAD mismatch must fail
        // authentication (and throw, never masquerade as "missing").
        map[SecretVault.keyFor("rustmote/acl")] = map.getValue(SecretVault.keyFor("rustmote/device-ed25519"))
        assertFalse(SecretVault.aad("rustmote/device-ed25519").contentEquals(SecretVault.aad("rustmote/acl")))
        var threw = false
        try {
            store.load("rustmote/acl")
        } catch (_: IllegalStateException) {
            threw = true
        }
        assertTrue("renamed ciphertext must fail decryption, not return null", threw)
        // The original entry still decrypts (non-destructive failure).
        assertArrayEquals(byteArrayOf(7, 7, 7), store.load("rustmote/device-ed25519"))
    }

    @Test
    fun tamperedOrTruncatedCiphertextThrowsInsteadOfRegeneratingIdentity() {
        val map = mutableMapOf<String, String>()
        val store = vault(newKey(), map)
        store.store("device", byteArrayOf(1, 2, 3, 4))
        val key = SecretVault.keyFor("device")
        val packed = Base64.getDecoder().decode(map.getValue(key))

        val tampered = packed.copyOf()
        tampered[tampered.size - 1] = (tampered[tampered.size - 1].toInt() xor 0x01).toByte()
        map[key] = Base64.getEncoder().encodeToString(tampered)
        assertThrowsIllegalState { store.load("device") }

        val truncated = packed.copyOf(SecretVault.IV_BYTES)
        map[key] = Base64.getEncoder().encodeToString(truncated)
        assertThrowsIllegalState { store.load("device") }

        val badVersion = packed.copyOf()
        badVersion[0] = 1
        map[key] = Base64.getEncoder().encodeToString(badVersion)
        assertThrowsIllegalState { store.load("device") }

        map[key] = "not-base64!!!"
        assertThrowsIllegalState { store.load("device") }
    }

    @Test
    fun commitFailureIsReportedNotSwallowed() {
        val map = mutableMapOf<String, String>()
        val failingWrite = vault(newKey(), map, writeResult = false)
        var threw = false
        try {
            failingWrite.store("device", byteArrayOf(1))
        } catch (_: IllegalStateException) {
            threw = true
        }
        assertTrue("failed commit must throw", threw)
        assertTrue(map.isEmpty())

        val failingRemove = vault(newKey(), map, removeResult = false)
        var removeThrew = false
        try {
            failingRemove.delete("device")
        } catch (_: IllegalStateException) {
            removeThrew = true
        }
        assertTrue("failed delete commit must throw", removeThrew)
    }

    private fun assertThrowsIllegalState(block: () -> Unit) {
        var threw = false
        try {
            block()
        } catch (_: IllegalStateException) {
            threw = true
        }
        assertTrue("expected IllegalStateException", threw)
    }
}
