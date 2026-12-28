package dev.rustmote.bridge

import java.security.GeneralSecurityException
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Pure AES-256-GCM secret vault logic (JVM unit-testable).
 *
 * `AndroidSecretStore` supplies the AndroidKeyStore master key and
 * SharedPreferences persistence. Every entry is bound to its name via AAD so
 * ciphertext copied to another entry name fails authentication, and decryption
 * failures are thrown (never reported as "not found", which would silently
 * regenerate the device identity or wipe the paired ACL).
 */
class SecretVault(
    private val keyProvider: () -> SecretKey,
    private val read: (String) -> String?,
    private val write: (String, String) -> Boolean,
    private val remove: (String) -> Boolean,
) {
    /** Returns `null` only when the entry is absent; throws on decrypt errors. */
    fun load(name: String): ByteArray? {
        val encoded = read(keyFor(name)) ?: return null
        return try {
            decrypt(name, encoded)
        } catch (t: Throwable) {
            throw IllegalStateException("secret '$name' could not be decrypted", t)
        }
    }

    fun store(name: String, value: ByteArray) {
        try {
            val encoded = encrypt(name, value)
            if (!write(keyFor(name), encoded)) {
                throw IllegalStateException("could not persist secret '$name'")
            }
        } finally {
            value.fill(0)
        }
    }

    fun delete(name: String) {
        if (!remove(keyFor(name))) {
            throw IllegalStateException("could not delete secret '$name'")
        }
    }

    private fun encrypt(name: String, plain: ByteArray): String {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, keyProvider())
        cipher.updateAAD(aad(name))
        val ciphertext = cipher.doFinal(plain)
        val iv = cipher.iv
        if (iv.size != IV_BYTES) {
            throw GeneralSecurityException("unexpected GCM IV length ${iv.size}")
        }
        val packed = ByteArray(1 + IV_BYTES + ciphertext.size)
        packed[0] = FORMAT_VERSION
        System.arraycopy(iv, 0, packed, 1, IV_BYTES)
        System.arraycopy(ciphertext, 0, packed, 1 + IV_BYTES, ciphertext.size)
        return Base64.getEncoder().encodeToString(packed)
    }

    private fun decrypt(name: String, encoded: String): ByteArray {
        val packed = Base64.getDecoder().decode(encoded)
        if (packed.size <= 1 + IV_BYTES || packed[0] != FORMAT_VERSION) {
            throw GeneralSecurityException("invalid secret envelope")
        }
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(
            Cipher.DECRYPT_MODE,
            keyProvider(),
            GCMParameterSpec(GCM_TAG_BITS, packed, 1, IV_BYTES),
        )
        cipher.updateAAD(aad(name))
        return cipher.doFinal(packed, 1 + IV_BYTES, packed.size - 1 - IV_BYTES)
    }

    companion object {
        const val FORMAT_VERSION: Byte = 2
        const val IV_BYTES = 12
        const val GCM_TAG_BITS = 128
        private const val TRANSFORMATION = "AES/GCM/NoPadding"

        fun keyFor(name: String): String = "secret:v$FORMAT_VERSION:$name"
        fun aad(name: String): ByteArray = "rustmote:v$FORMAT_VERSION:$name".toByteArray(Charsets.UTF_8)
    }
}
