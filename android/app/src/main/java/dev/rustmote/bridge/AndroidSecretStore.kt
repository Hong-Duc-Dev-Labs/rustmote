package dev.rustmote.bridge

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.security.KeyStore
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

/**
 * AES-256-GCM secret storage backed by AndroidKeyStore.
 *
 * Rust (`JniSecretStore`) calls [load], [store] and [delete] through JNI to
 * persist the device Ed25519 key and the paired-peer ACL without plaintext disk.
 * SharedPreferences holds only `base64(version || iv || ciphertext)`; all
 * envelope/AAD/error semantics live in [SecretVault].
 */
class AndroidSecretStore(context: Context) {
    private val prefs = context.applicationContext
        .getSharedPreferences("rustmote_secrets", Context.MODE_PRIVATE)

    private val vault = SecretVault(
        keyProvider = ::encryptionKey,
        read = { key -> prefs.getString(key, null) },
        write = { key, value -> prefs.edit().putString(key, value).commit() },
        remove = { key -> prefs.edit().remove(key).commit() },
    )

    @Synchronized
    fun load(name: String): ByteArray? = vault.load(name)

    @Synchronized
    fun store(name: String, value: ByteArray) = vault.store(name, value)

    @Synchronized
    fun delete(name: String) = vault.delete(name)

    private fun encryptionKey(): SecretKey {
        val keyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        (keyStore.getEntry(KEY_ALIAS, null) as? KeyStore.SecretKeyEntry)?.let { return it.secretKey }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        generator.init(
            KeyGenParameterSpec.Builder(
                KEY_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return generator.generateKey()
    }

    companion object {
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val KEY_ALIAS = "rustmote_master_v1"
    }
}
