package com.rdreh.voice

import android.Manifest
import android.content.Intent
import android.content.pm.PackageInfo
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.speech.tts.TextToSpeech
import android.text.TextUtils
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.security.MessageDigest
import java.util.Locale
import kotlin.concurrent.thread

class MainActivity : AppCompatActivity(), TextToSpeech.OnInitListener {
    private lateinit var urlInput: EditText
    private lateinit var tokenInput: EditText
    private lateinit var speechModeBtn: Button
    private lateinit var updateBtn: Button
    private lateinit var statusText: TextView
    private lateinit var windowsRow: LinearLayout
    private lateinit var panesContainer: LinearLayout

    private var speechMode: String = Prefs.MODE_FULL
    private val refreshHandler = Handler(Looper.getMainLooper())
    @Volatile private var isRefreshing = false
    private val autoRefreshTask = object : Runnable {
        override fun run() {
            refreshPanes()
            refreshHandler.postDelayed(this, 3000L)
        }
    }
    private var selectedWindowIndex: Int? = -1 // -1 = Agent Center, null = All windows
    private val centerFilters = listOf(
        "all" to "All", "needs_input" to "Needs you", "working" to "Working",
        "ready" to "Ready", "inactive" to "Inactive",
    )
    private var centerFilter = "all"
    private var lastState: JSONObject? = null
    private var lastTails: JSONObject = JSONObject()
    private var dashboardSnapshot: Pair<String, String>? = null
    private var updateCheckGeneration = 0
    private var installingUpdate = false
    private val dismissedPromptFingerprints = mutableMapOf<Int, String>()
    private var tts: TextToSpeech? = null
    private var ttsReady = false

    private val permLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        tts = TextToSpeech(this, this)
        speechMode = Prefs.getSpeechMode(this)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(12), dp(16), dp(16))
        }

        val title = TextView(this).apply {
            text = "rdreh-voice"
            textSize = 22f
            setTypeface(null, Typeface.BOLD)
        }
        urlInput = EditText(this).apply {
            hint = "Server URL (e.g. http://10.0.0.100:8765)"
            setText(Prefs.getUrl(this@MainActivity))
        }
        tokenInput = EditText(this).apply {
            hint = "RDR_VOICE_TOKEN (optional)"
            setText(Prefs.getToken(this@MainActivity))
        }
        speechModeBtn = Button(this).apply {
            updateSpeechModeLabel(this)
            setOnClickListener {
                speechMode = when (speechMode) {
                    Prefs.MODE_FULL -> Prefs.MODE_BRIEF
                    Prefs.MODE_BRIEF -> Prefs.MODE_SILENT
                    else -> Prefs.MODE_FULL
                }
                Prefs.setSpeechMode(this@MainActivity, speechMode)
                updateSpeechModeLabel(this)
            }
        }
        statusText = TextView(this).apply {
            text = "Service: ${if (RdrVoiceService.isRunning.get()) "running" else "stopped"}"
            setPadding(0, 12, 0, 12)
        }

        val controlsRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            val saveBtn = Button(this@MainActivity).apply {
                text = "Save & Refresh"
                setOnClickListener {
                    Prefs.save(
                        this@MainActivity,
                        urlInput.text.toString(),
                        tokenInput.text.toString(),
                        speechMode,
                    )
                    refreshPanes()
                    checkAppUpdate()
                }
            }
            val serviceBtn = Button(this@MainActivity).apply {
                text = "Start Monitor"
                setOnClickListener {
                    Prefs.save(
                        this@MainActivity,
                        urlInput.text.toString(),
                        tokenInput.text.toString(),
                        speechMode,
                    )
                    val svc = Intent(this@MainActivity, RdrVoiceService::class.java)
                    ContextCompat.startForegroundService(this@MainActivity, svc)
                    statusText.text = "Monitor service started."
                    checkAppUpdate()
                }
            }
            addView(saveBtn)
            addView(serviceBtn)
        }

        val settingsPanel = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
        }
        val actionRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            val speakBtn = Button(this@MainActivity).apply {
                text = "Speak"
                setOnClickListener {
                    startActivity(Intent(this@MainActivity, VoiceCaptureActivity::class.java))
                }
            }
            val assistantBtn = Button(this@MainActivity).apply {
                text = "Assistant Settings"
                setOnClickListener {
                    startActivity(Intent(Settings.ACTION_VOICE_INPUT_SETTINGS))
                }
            }
            updateBtn = Button(this@MainActivity).apply {
                text = "Update App"
                isEnabled = false
                setOnClickListener { installAppUpdate() }
            }
            addView(speakBtn)
            addView(Button(this@MainActivity).apply {
                text = "Settings"
                setOnClickListener {
                    val show = settingsPanel.visibility != View.VISIBLE
                    settingsPanel.visibility = if (show) View.VISIBLE else View.GONE
                    text = if (show) "Hide settings" else "Settings"
                    if (show) checkAppUpdate()
                }
            })
            listOf(urlInput, tokenInput, speechModeBtn, controlsRow, assistantBtn, updateBtn)
                .forEach { settingsPanel.addView(it) }
        }
        windowsRow = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        val windowsScroll = HorizontalScrollView(this).apply { addView(windowsRow) }

        panesContainer = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }

        listOf(
            title,
            actionRow,
            Button(this).apply {
                text = "New pane"
                isAllCaps = false
                setOnClickListener { browseLaunchFolder() }
            },
            settingsPanel,
            statusText,
            windowsScroll,
            panesContainer,
        ).forEach { root.addView(it) }

        val scroll = ScrollView(this).apply {
            clipToPadding = false
            addView(root)
        }
        ViewCompat.setOnApplyWindowInsetsListener(scroll) { v, windowInsets ->
            val insets = windowInsets.getInsets(WindowInsetsCompat.Type.systemBars())
            v.setPadding(insets.left, insets.top, insets.right, insets.bottom)
            windowInsets
        }
        setContentView(scroll)
        requestRuntimePermissions()
    }

    override fun onResume() {
        super.onResume()
        refreshHandler.removeCallbacks(autoRefreshTask)
        refreshHandler.post(autoRefreshTask)
        checkAppUpdate()
    }

    override fun onPause() {
        refreshHandler.removeCallbacks(autoRefreshTask)
        super.onPause()
    }

    override fun onDestroy() {
        tts?.shutdown()
        super.onDestroy()
    }

    override fun onInit(status: Int) {
        if (status == TextToSpeech.SUCCESS) {
            tts?.language = Locale.US
            tts?.setSpeechRate(1.08f)
            ttsReady = true
        }
    }

    private fun updateSpeechModeLabel(btn: Button) {
        btn.text = when (speechMode) {
            Prefs.MODE_BRIEF -> "Alerts: Brief (finish only)"
            Prefs.MODE_SILENT -> "Alerts: Silent (no TTS)"
            else -> "Alerts: Full (read output)"
        }
    }

    private fun requestRuntimePermissions() {
        val perms = mutableListOf(Manifest.permission.RECORD_AUDIO)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            perms.add(Manifest.permission.BLUETOOTH_CONNECT)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            perms.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        permLauncher.launch(perms.toTypedArray())
    }

    private fun refreshPanes() {
        if (isRefreshing) return
        isRefreshing = true
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        thread {
            val res = runCatching { RdrApiClient.getJson(url, token, "/api/panes") }
                .getOrElse { JSONObject().put("ok", false).put("error", it.message ?: "Failed") }
            var tailsObj = JSONObject()
            if (res.optBoolean("ok", false)) {
                val panes = res.optJSONArray("panes") ?: JSONArray()
                val ids = (0 until panes.length()).map { panes.getJSONObject(it).optInt("id") }
                for (batch in ids.chunked(16)) {
                    val tails = runCatching {
                        RdrApiClient.getJson(url, token, "/api/tails?panes=${batch.joinToString(",")}&lines=30")
                            .optJSONObject("tails")
                    }.getOrNull() ?: continue
                    for (id in tails.keys()) tailsObj.put(id, tails.getJSONObject(id))
                }
            }
            runOnUiThread {
                isRefreshing = false
                if (!res.optBoolean("ok", false)) {
                    statusText.text = "Error: ${res.optString("error", "offline")}"
                    return@runOnUiThread
                }
                lastState = res
                lastTails = tailsObj
                val c = res.optJSONObject("counts")
                val total = c?.optInt("total", 0) ?: 0
                val busy = c?.optInt("busy", 0) ?: 0
                val done = c?.optInt("finished", 0) ?: 0
                statusText.text = "Connected: $total agents ($busy working, $done done)"
                val visibleTails = tailsObj.keys().asSequence().sorted().map { id ->
                    val tail = tailsObj.getJSONObject(id)
                    listOf(id, tail.optString("kind"), tail.optString("spoken"),
                        tail.optString("question"), tail.optString("options"), tail.optString("numbered_menu"))
                }.toList()
                val snapshot = res.toString() to visibleTails.toString()
                if (snapshot != dashboardSnapshot) {
                    dashboardSnapshot = snapshot
                    renderDashboard(res)
                }
            }
        }
    }

    private fun renderDashboard(state: JSONObject) {
        windowsRow.removeAllViews()
        panesContainer.removeAllViews()

        val workspaces = state.optJSONArray("workspaces") ?: JSONArray()
        val panes = state.optJSONArray("panes") ?: JSONArray()
        val paneById = mutableMapOf<Int, JSONObject>()
        for (i in 0 until panes.length()) {
            val p = panes.getJSONObject(i)
            paneById[p.optInt("id")] = p
        }

        val agentsOnlyBtn = Button(this).apply {
            text = "Agent Center"
            alpha = if (selectedWindowIndex == -1) 1.0f else 0.6f
            setOnClickListener {
                selectedWindowIndex = -1
                lastState?.let(::renderDashboard)
            }
        }
        windowsRow.addView(agentsOnlyBtn)

        val allBtn = Button(this).apply {
            text = "All (${panes.length()})"
            alpha = if (selectedWindowIndex == null) 1.0f else 0.6f
            setOnClickListener {
                selectedWindowIndex = null
                lastState?.let(::renderDashboard)
            }
        }
        windowsRow.addView(allBtn)

        for (i in 0 until workspaces.length()) {
            val ws = workspaces.getJSONObject(i)
            val idx = ws.optInt("index")
            val name = ws.optString("name", "win $idx")
            val wsPanes = ws.optJSONArray("panes") ?: JSONArray()
            if (wsPanes.length() == 0) continue
            val btn = Button(this).apply {
                text = "$idx · $name"
                alpha = if (selectedWindowIndex == idx) 1.0f else 0.65f
                setOnClickListener {
                    selectedWindowIndex = idx
                    lastState?.let(::renderDashboard)
                }
            }
            windowsRow.addView(btn)
        }

        if (selectedWindowIndex == -1) {
            panesContainer.addView(Button(this).apply {
                text = centerFilters.first { it.first == centerFilter }.second
                isAllCaps = false
                setOnClickListener {
                    AlertDialog.Builder(this@MainActivity)
                        .setTitle("Agent Center status")
                        .setSingleChoiceItems(
                            centerFilters.map { it.second }.toTypedArray(),
                            centerFilters.indexOfFirst { it.first == centerFilter },
                        ) { dialog, index ->
                            centerFilter = centerFilters[index].first
                            dialog.dismiss()
                            renderDashboard(state)
                        }
                        .show()
                }
            })
            val entries = paneById.values
                .map { pane -> pane to centerStatus(pane) }
                .filter { (_, status) -> centerFilter == "all" || centerFilter == status }
                .sortedBy { (_, status) -> centerFilters.indexOfFirst { it.first == status } }
            entries.forEach { (pane, _) -> panesContainer.addView(buildPaneCard(pane)) }
            if (entries.isEmpty()) {
                panesContainer.addView(TextView(this).apply {
                    text = "No panes in this view."
                    setPadding(0, 16, 0, 16)
                })
            }
            return
        }

        for (i in 0 until workspaces.length()) {
            val ws = workspaces.getJSONObject(i)
            val idx = ws.optInt("index")
            if (selectedWindowIndex != null && selectedWindowIndex != idx) continue
            val name = ws.optString("name", "window $idx")
            val wsPanes = ws.optJSONArray("panes") ?: JSONArray()
            if (wsPanes.length() == 0) continue

            val groupHeader = TextView(this).apply {
                text = "Window $idx · $name"
                textSize = 15f
                setTextColor(Color.parseColor("#93C5FD"))
                setPadding(0, 16, 0, 6)
            }
            panesContainer.addView(groupHeader)

            for (j in 0 until wsPanes.length()) {
                val p = wsPanes.optJSONObject(j) ?: paneById[wsPanes.optInt(j)] ?: continue
                panesContainer.addView(buildPaneCard(p))
            }
        }
    }

    private fun dp(value: Int): Int =
        (value * resources.displayMetrics.density + 0.5f).toInt()

    private fun browseLaunchFolder(path: String? = null) {
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        val query = path?.let { "?path=${Uri.encode(it)}" }.orEmpty()
        thread {
            val result = runCatching {
                RdrApiClient.getJson(url, token, "/api/directories$query").also {
                    check(it.optBoolean("ok")) { it.optString("error", "Could not list folders.") }
                }
            }
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                result.onSuccess(::showLaunchFolder).onFailure { showLaunchError(it) }
            }
        }
    }

    private fun showLaunchFolder(folder: JSONObject) {
        val path = folder.getString("path")
        val directories = folder.optJSONArray("directories") ?: JSONArray()
        val entries = mutableListOf<Pair<String, String>>()
        if (!folder.isNull("parent")) entries.add("↑ Parent folder" to folder.getString("parent"))
        for (i in 0 until directories.length()) {
            val child = directories.getJSONObject(i)
            entries.add(child.getString("name") to child.getString("path"))
        }
        AlertDialog.Builder(this)
            .setTitle(path)
            .setItems(entries.map { it.first }.toTypedArray()) { _, index ->
                browseLaunchFolder(entries[index].second)
            }
            .setPositiveButton("Use this folder") { _, _ -> showAgentPicker(folder) }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun showAgentPicker(folder: JSONObject) {
        val path = folder.getString("path")
        val agents = folder.optJSONArray("agents") ?: JSONArray()
        val choices = (0 until agents.length()).map { agents.getJSONObject(it) }
        val labels = choices.map {
            it.getString("label") + if (it.optBoolean("available")) "" else " · unavailable"
        }
        AlertDialog.Builder(this)
            .setTitle("Start in ${File(path).name.ifEmpty { path }}")
            .setItems(labels.toTypedArray()) { _, index ->
                val agent = choices[index]
                if (agent.optBoolean("available")) {
                    showSpawnDestination(path, agent)
                } else {
                    showLaunchError(IllegalStateException("${agent.getString("label")} was not found on the rdreh host."))
                }
            }
            .setNegativeButton("Back") { _, _ -> showLaunchFolder(folder) }
            .show()
    }

    private fun showSpawnDestination(path: String, agent: JSONObject) {
        val workspaces = lastState?.optJSONArray("workspaces") ?: JSONArray()
        val windows = (0 until workspaces.length()).map { workspaces.getJSONObject(it) }
        val destinations = windows.map { "Window ${it.getInt("index")} · ${it.optString("name")}" }.toMutableList()
        if (windows.size < 10) destinations.add(0, "New window")
        AlertDialog.Builder(this)
            .setTitle("Open ${agent.getString("label")} in")
            .setItems(destinations.toTypedArray()) { _, index ->
                val window = windows.getOrNull(if (windows.size < 10) index - 1 else index)
                launchPane(path, agent.getString("id"), window?.getInt("index"))
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun launchPane(path: String, agent: String, workspace: Int?) {
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        val body = JSONObject().put("path", path).put("agent", agent).put("workspace", workspace)
        thread {
            val result = runCatching {
                RdrApiClient.postJson(url, token, "/api/spawn", body).also {
                    check(it.optBoolean("ok")) { it.optString("error", "Could not open pane.") }
                }
            }
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                result.onSuccess {
                    selectedWindowIndex = it.getInt("workspace")
                    dashboardSnapshot = null
                    refreshPanes()
                }.onFailure { showLaunchError(it) }
            }
        }
    }

    private fun showLaunchError(error: Throwable) {
        AlertDialog.Builder(this)
            .setMessage(error.message ?: "Could not open pane.")
            .setPositiveButton("OK", null)
            .show()
    }

    private fun hasDecision(p: JSONObject): Boolean {
        val tail = lastTails.optJSONObject(p.optInt("id").toString())
        val kind = tail?.optString("kind")
        val status = p.optString("center_status", if (p.optString("state") == "working") "working" else "ready")
        return status == "needs_input" ||
            ((status == "ready" || (status == "working" && tail?.optBoolean("numbered_menu") == true)) &&
                (kind == "action" || kind == "question"))
    }

    private fun centerStatus(p: JSONObject): String = when {
        !p.optBoolean("agent") -> "inactive"
        hasDecision(p) -> "needs_input"
        p.optString("state") == "working" -> "working"
        else -> p.optString("center_status", "ready")
    }

    private fun paneText(value: String, size: Float, color: Int = Color.WHITE): TextView =
        TextView(this).apply {
            text = value
            textSize = size
            setTextColor(color)
            setLineSpacing(dp(3).toFloat(), 1f)
        }

    private fun buildPaneCard(p: JSONObject): LinearLayout {
        val paneId = p.optInt("id")
        val agentNum = p.optInt("agent_num")
        val who = if (agentNum > 0) "Agent $agentNum" else "Pane $paneId"
        val job = p.optString("job_label").ifBlank { p.optString("title") }
            .takeUnless { it.equals("unknown", ignoreCase = true) }.orEmpty()
        val label = if (job.isBlank()) who else "$who · $job"
        val working = p.optString("state") == "working"
        val tail = lastTails.optJSONObject(paneId.toString())
        val question = tail?.optString("question")?.trim().orEmpty()
        val options = tail?.optJSONArray("options")
        val preview = tail?.optString("spoken")?.trim().orEmpty()
        val fingerprint = "$question\n${options?.toString().orEmpty()}"
        val hasDecision = hasDecision(p)
        if (!hasDecision && tail != null) dismissedPromptFingerprints.remove(paneId)
        val showDecision = hasDecision && dismissedPromptFingerprints[paneId] != fingerprint
        val accent = Color.parseColor(if (showDecision) "#FBBF24" else "#93C5FD")

        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(14), dp(12), dp(14), dp(8))
            background = GradientDrawable().apply {
                setColor(Color.parseColor("#111827"))
                cornerRadius = dp(10).toFloat()
                setStroke(dp(1), if (showDecision) accent else Color.parseColor("#475569"))
            }
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT,
            ).apply { topMargin = dp(10) }

            val status = when {
                hasDecision -> "Needs input"
                working -> "Working"
                centerStatus(p) == "inactive" -> "Inactive"
                else -> "Ready"
            }
            val launcher = p.optString("launcher")
            val window = if (selectedWindowIndex == -1) "W${p.optInt("workspace_index")} · ${p.optString("workspace_name")}" else ""
            val heading = listOf(who, launcher, status, window).filter { it.isNotBlank() }.joinToString(" · ")
            addView(paneText(heading, 15f, accent).apply {
                setTypeface(null, Typeface.BOLD)
            })
            if (job.isNotBlank()) addView(paneText(job, 16f))
            val compactPercent = p.optInt("codex_auto_compact_percent")
            if (compactPercent > 0 && !hasDecision && centerStatus(p) in listOf("working", "ready")) {
                addView(paneText("Auto-compact at ${compactPercent}%", 14f))
            }

            if (showDecision) {
                val prompt = question.ifBlank { preview }
                if (prompt.isNotBlank()) {
                    addView(paneText(prompt, 18f).apply {
                        setPadding(0, dp(10), 0, dp(4))
                        setTextIsSelectable(true)
                    })
                }
                for (i in 0 until (options?.length() ?: 0)) {
                    val option = options?.optJSONObject(i) ?: continue
                    val number = option.optInt("num")
                    val choice = "$number. ${option.optString("label")}"
                    if (tail.optBoolean("numbered_menu")) {
                        addView(Button(this@MainActivity).apply {
                            text = choice
                            textSize = 17f
                            isAllCaps = false
                            setOnClickListener {
                                AlertDialog.Builder(this@MainActivity)
                                    .setMessage(choice)
                                    .setNegativeButton("Cancel", null)
                                    .setPositiveButton("Choose") { _, _ -> quickSend(paneId, number.toString()) }
                                    .show()
                            }
                        })
                    } else {
                        addView(paneText(choice, 17f).apply {
                            setPadding(dp(8), dp(4), 0, dp(4))
                            setTextIsSelectable(true)
                        })
                    }
                }
            } else if (!working && !hasDecision && preview.isNotEmpty()) {
                addView(paneText(preview, 17f).apply {
                    setPadding(0, dp(8), 0, dp(4))
                    maxLines = 5
                    ellipsize = TextUtils.TruncateAt.END
                })
            }

            addView(LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                val actions = listOf(
                    "Read" to { readPane(paneId, label) },
                    "Reply" to { promptAndSend(paneId, label) },
                    "More" to {
                        showPaneActions(paneId, label, p.optString("cwd"), if (showDecision) fingerprint else null)
                    },
                )
                actions.forEach { (name, action) ->
                    addView(Button(this@MainActivity).apply {
                        text = name
                        isAllCaps = false
                        setOnClickListener { action() }
                    }, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                }
            })
        }
    }

    private fun showPaneActions(paneId: Int, label: String, cwd: String, fingerprint: String?) {
        val actions = mutableListOf("See reply", "Show terminal")
        if (cwd.isNotBlank()) actions.add("New pane here")
        actions.addAll(listOf("Compact", "Clear chat"))
        if (fingerprint != null) actions.add("Dismiss decision")
        AlertDialog.Builder(this)
            .setTitle(label)
            .setItems(actions.toTypedArray()) { _, index ->
                when (actions[index]) {
                    "See reply" -> showPaneText(paneId)
                    "Show terminal" -> showTerminalHistory(paneId, label)
                    "New pane here" -> browseLaunchFolder(cwd)
                    "Compact" -> quickSend(paneId, "/compact")
                    "Clear chat" -> AlertDialog.Builder(this)
                        .setMessage("Clear this chat?")
                        .setNegativeButton("Cancel", null)
                        .setPositiveButton("Clear") { _, _ -> quickSend(paneId, "/clear") }
                        .show()
                    "Dismiss decision" -> {
                        if (fingerprint != null) dismissedPromptFingerprints[paneId] = fingerprint
                        lastState?.let(::renderDashboard)
                    }
                }
            }
            .show()
    }

    private fun showTerminalHistory(paneId: Int, label: String) {
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        val content = TextView(this).apply {
            text = "Loading terminal history…"
            textSize = 14f
            typeface = Typeface.MONOSPACE
            setTextIsSelectable(true)
            setPadding(dp(16), dp(12), dp(16), dp(12))
        }
        val scroll = ScrollView(this).apply { addView(content) }
        val dialog = AlertDialog.Builder(this)
            .setTitle("$label · Terminal")
            .setView(scroll)
            .setPositiveButton("Close", null)
            .show()
        thread {
            val result = runCatching {
                RdrApiClient.getJson(url, token, "/api/tail?pane=$paneId&lines=500&history=1").let { tail ->
                    check(tail.optBoolean("ok")) { tail.optString("error", "Could not read terminal.") }
                    tail.getString("text") to tail.optBoolean("history")
                }
            }
            runOnUiThread {
                if (!dialog.isShowing || isDestroyed) return@runOnUiThread
                content.text = result.fold(
                    onSuccess = { (text, fullHistory) ->
                        if (!fullHistory) dialog.setTitle("$label · Last 500 lines")
                        text.ifBlank { "No recent terminal output." }
                    },
                    onFailure = { it.message ?: "Could not read terminal." },
                )
                if (result.isSuccess) scroll.post { scroll.fullScroll(View.FOCUS_DOWN) }
            }
        }
    }

    private fun showPaneText(paneId: Int, tail: JSONObject? = lastTails.optJSONObject(paneId.toString())) {
        val text = tail?.optString("message")?.ifBlank { tail.optString("spoken") }
        val content = TextView(this).apply {
            this.text = text.orEmpty().ifBlank { "No recent output." }
            textSize = 17f
            setTextIsSelectable(true)
            setPadding(dp(20), dp(12), dp(20), dp(12))
        }
        AlertDialog.Builder(this)
            .setTitle("Latest reply")
            .setView(ScrollView(this).apply { addView(content) })
            .setPositiveButton("Close", null)
            .show()
    }

    private fun promptAndSend(paneId: Int, label: String) {
        val input = EditText(this).apply { hint = "Type message for $label" }
        AlertDialog.Builder(this)
            .setTitle("Send to $label")
            .setView(input)
            .setPositiveButton("Send") { _, _ ->
                val msg = input.text.toString().trim()
                if (msg.isNotEmpty()) quickSend(paneId, msg)
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun readPane(paneId: Int, label: String) {
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        thread {
            val tail = runCatching { RdrApiClient.getJson(url, token, "/api/tail?pane=$paneId&lines=40") }
                .getOrNull()
            val spoken = tail?.optString("spoken", "")?.ifEmpty { "No output." } ?: "Failed to read."
            runOnUiThread {
                if (ttsReady && speechMode != Prefs.MODE_SILENT) {
                    val msg = if (speechMode == Prefs.MODE_BRIEF) "$label." else "$label. $spoken"
                    tts?.speak(msg, TextToSpeech.QUEUE_FLUSH, null, "manual-$paneId")
                } else if (tail != null) {
                    showPaneText(paneId, tail)
                } else {
                    statusText.text = spoken
                }
            }
        }
    }

    private fun quickSend(paneId: Int, text: String) {
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        thread {
            runCatching {
                RdrApiClient.postJson(
                    url,
                    token,
                    "/api/send",
                    JSONObject().put("pane", paneId).put("text", text).put("enter", true),
                )
            }
            runOnUiThread {
                refreshPanes()
                refreshHandler.postDelayed({ refreshPanes() }, 600L)
                refreshHandler.postDelayed({ refreshPanes() }, 1600L)
            }
        }
    }

    @Suppress("DEPRECATION")
    private fun versionCode(info: PackageInfo): Long =
        if (Build.VERSION.SDK_INT >= 28) info.longVersionCode else info.versionCode.toLong()

    @Suppress("DEPRECATION")
    private fun installedApp(): PackageInfo = packageManager.getPackageInfo(packageName, 0)

    private fun checkAppUpdate() {
        if (installingUpdate) return
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        val generation = ++updateCheckGeneration
        updateBtn.isEnabled = false
        updateBtn.text = "Checking for update…"
        thread {
            val res = runCatching { RdrApiClient.getJson(url, token, "/api/app/version") }.getOrNull()
            val installed = installedApp()
            val code = res?.optLong("version_code") ?: 0
            val latest = res?.optString("version_name").orEmpty().ifEmpty { code.toString() }
            val available = res?.optBoolean("available") == true && code > versionCode(installed)
            runOnUiThread {
                if (generation != updateCheckGeneration || isDestroyed) return@runOnUiThread
                updateBtn.isEnabled = available
                updateBtn.text = when {
                    available -> "Update ${installed.versionName} → $latest"
                    res?.optBoolean("ok") != true -> "Update check unavailable"
                    res.optBoolean("available") && code <= 0 -> "Update version unavailable"
                    else -> "No update available · ${installed.versionName}"
                }
            }
        }
    }

    @Suppress("DEPRECATION")
    private fun installAppUpdate() {
        if (!updateBtn.isEnabled || installingUpdate) return
        installingUpdate = true
        updateCheckGeneration++
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        statusText.text = "Checking for an update..."
        updateBtn.isEnabled = false
        thread {
            val installed = installedApp()
            val result = runCatching {
                val ver = RdrApiClient.getJson(url, token, "/api/app/version")
                check(ver.optBoolean("available")) { "No APK is available on the server." }
                val code = ver.optLong("version_code")
                check(code > 0) { "The server APK has no version information." }
                if (code <= versionCode(installed)) return@runCatching null
                if (!packageManager.canRequestPackageInstalls()) throw InstallPermissionRequired()
                val dest = File(cacheDir, "updates/rdreh-voice.apk")
                RdrApiClient.downloadFile(url, token, "/api/app/apk", dest)
                val hash = MessageDigest.getInstance("SHA-256").digest(dest.readBytes())
                check(hash.joinToString("") { "%02x".format(it) } == ver.getString("sha256")) {
                    "The APK differs from the advertised release. Check for an update again."
                }
                val archive = packageManager.getPackageArchiveInfo(dest.path, 0)
                check(archive != null && archive.packageName == packageName && versionCode(archive) == code) {
                    "The APK package or version differs from the advertised release."
                }
                dest
            }
            runOnUiThread {
                installingUpdate = false
                if (isFinishing || isDestroyed) return@runOnUiThread
                val error = result.exceptionOrNull()
                if (error is InstallPermissionRequired) {
                    statusText.text = "Allow 'Install unknown apps', then check for the update again."
                    startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:$packageName")))
                    return@runOnUiThread
                }
                val dest = result.getOrNull()
                if (dest == null) {
                    statusText.text = error?.message ?: "No newer build. Installed version ${installed.versionName}."
                    checkAppUpdate()
                    return@runOnUiThread
                }
                val uri = FileProvider.getUriForFile(this, "$packageName.fileprovider", dest)
                val installIntent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, "application/vnd.android.package-archive")
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                startActivity(installIntent)
            }
        }
    }

    private class InstallPermissionRequired : RuntimeException()
}
