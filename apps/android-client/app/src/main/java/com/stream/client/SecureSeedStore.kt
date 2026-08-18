package com.stream.client

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.File
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Device identity seed storage. The 32-byte Ed25519 seed is generated once,
 * wrapped with an AES-256-GCM key that lives in the Android Keystore
 * (non-exportable, hardware-backed where available), and persisted as
 * `identity.bin` = [12-byte IV][ciphertext+tag]. The plaintext seed exists
 * only in memory, passed straight to the Rust core.
 */
class SecureSeedStore(private val context: Context) {

    private val alias = "stream-identity-wrap"
    private val file: File get() = File(context.filesDir, "identity.bin")

    fun loadOrCreate(): ByteArray {
        val key = wrappingKey()
        if (file.exists()) {
            val blob = file.readBytes()
            require(blob.size > 12) { "corrupt identity file" }
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, blob, 0, 12))
            return cipher.doFinal(blob, 12, blob.size - 12)
        }
        val seed = ByteArray(32).also { SecureRandom().nextBytes(it) }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key)
        val out = cipher.iv + cipher.doFinal(seed)
        val tmp = File(context.filesDir, "identity.bin.tmp")
        tmp.writeBytes(out)
        tmp.renameTo(file)
        return seed
    }

    fun destroy() {
        file.delete()
        KeyStore.getInstance("AndroidKeyStore").apply { load(null) }.deleteEntry(alias)
    }

    private fun wrappingKey(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getKey(alias, null) as? SecretKey)?.let { return it }
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        gen.init(
            KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build()
        )
        return gen.generateKey()
    }
}
