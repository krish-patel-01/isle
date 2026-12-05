// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** The laptop this phone is paired with: its id for this phone, its name, and the secret, sealed by the Keystore. */
data class Laptop(val id: String, val name: String, val secret: ByteArray)

object Store {
    private const val PREFS = "link"
    private const val ALIAS = "k-isle-link"

    // The laptop as last read: opening the secret is a trip to the Keystore, and the service asks often.
    @Volatile private var cached: Laptop? = null
    @Volatile private var loaded = false

    private fun prefs(context: Context) = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    private fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        generator.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build()
        )
        return generator.generateKey()
    }

    fun laptop(context: Context): Laptop? {
        if (loaded) return cached
        synchronized(this) {
            if (!loaded) {
                cached = read(context)
                loaded = true
            }
            return cached
        }
    }

    private fun read(context: Context): Laptop? {
        val prefs = prefs(context)
        val id = prefs.getString("id", null) ?: return null
        val sealed = prefs.getString("secret", null)?.let(Protocol::unb64) ?: return null
        val secret = try {
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, sealed.copyOfRange(0, 12)))
            cipher.doFinal(sealed.copyOfRange(12, sealed.size))
        } catch (e: Exception) {
            return null
        }
        return Laptop(id, prefs.getString("name", null) ?: "Laptop", secret)
    }

    fun pair(context: Context, laptop: Laptop) {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key())
        val sealed = cipher.iv + cipher.doFinal(laptop.secret)
        prefs(context).edit()
            .putString("id", laptop.id)
            .putString("name", laptop.name)
            .putString("secret", Protocol.b64(sealed))
            .apply()
        synchronized(this) {
            cached = laptop
            loaded = true
        }
    }

    fun rename(context: Context, name: String) {
        prefs(context).edit().putString("name", name).apply()
        synchronized(this) { cached = cached?.copy(name = name) }
    }

    fun forget(context: Context) {
        prefs(context).edit().clear().apply()
        synchronized(this) {
            cached = null
            loaded = true
        }
    }
}
