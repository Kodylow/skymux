package dev.skymux.background

import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.AppPrefs
import dev.skymux.state.ArrivedPage
import dev.skymux.state.CredentialStore
import dev.skymux.state.EngineConfig
import dev.skymux.state.PackList
import dev.skymux.state.SavedPages
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/** Has Android wake SkyMux to pack pages for a flight, on Wi-Fi unless mobile data is allowed. */
internal object PackJobs {
    private const val JOB_SOON = 7411
    private const val JOB_REPEAT = 7412

    /** The engine skips a round that comes sooner than this after the last one. */
    private val REPEAT_MS = TimeUnit.HOURS.toMillis(3)

    /** The wait grows by this after each try that left something to load. */
    private val RETRY_MS = TimeUnit.MINUTES.toMillis(1)

    /** Matches the jobs to [list]. [soon] also asks for a round as soon as the network allows. */
    fun arrange(context: Context, list: PackList, soon: Boolean) {
        val jobs = context.getSystemService(JobScheduler::class.java)
        if (!list.hasWork || !CredentialStore(context).hasRelay()) {
            jobs.cancel(JOB_SOON)
            jobs.cancel(JOB_REPEAT)
            return
        }
        val network = if (list.choices.mobileData) JobInfo.NETWORK_TYPE_ANY else JobInfo.NETWORK_TYPE_UNMETERED
        // Scheduling a job again would start its wait over.
        @Suppress("DEPRECATION")
        if (jobs.getPendingJob(JOB_REPEAT)?.networkType != network) {
            jobs.schedule(job(context, JOB_REPEAT, network).setPeriodic(REPEAT_MS).setRequiresBatteryNotLow(true).build())
        }
        if (soon) scheduleSoon(context, jobs, list, network)
    }

    private fun scheduleSoon(context: Context, jobs: JobScheduler, list: PackList, usual: Int) {
        val network = when {
            usual == JobInfo.NETWORK_TYPE_ANY || !list.hasKept || !list.choices.keptOnMobileData -> usual
            else -> JobInfo.NETWORK_TYPE_NOT_ROAMING
        }
        val job = { job(context, JOB_SOON, network).setBackoffCriteria(RETRY_MS, JobInfo.BACKOFF_POLICY_LINEAR) }
        // Someone waits for a kept page, and Android holds other jobs back while the phone is idle. It
        // refuses when SkyMux has had its share of these for the day.
        val hurries = list.hasKept && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
            jobs.schedule(job().setExpedited(true).build()) == JobScheduler.RESULT_SUCCESS
        if (!hurries) jobs.schedule(job().build())
    }

    /** After SkyMux was turned off, such as on landing, for what could not load in the air. */
    fun finishLater(context: Context) {
        val app = context.applicationContext
        SavedPages.readPackList(app) { arrange(app, it, soon = it.hasWork) }
    }

    private fun job(context: Context, id: Int, network: Int) =
        JobInfo.Builder(id, ComponentName(context, Components.PACK))
            .setRequiredNetworkType(network)
            .setPersisted(true)
}

class PackService : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        thread(name = "pack") {
            val before = SavedPages.readPackListNow(this)?.arrived.orEmpty()
            try {
                pack(params)
            } catch (e: Exception) {
                AppLogBuffer.log("PAGES", "Packing failed: ${e.javaClass.simpleName}")
            } catch (e: LinkageError) {
                AppLogBuffer.log("PAGES", "Packing failed: ${e.javaClass.simpleName}")
            } finally {
                finish(params, before)
            }
        }
        return true
    }

    /** Says which pages are here, and has Android try again for those that still have to load. */
    private fun finish(params: JobParameters, before: List<ArrivedPage>) {
        val list = SavedPages.readPackListNow(this)
        if (list == null || AppPrefs(this).passEnded()) return jobFinished(params, false)
        // Pages that came earlier are in there too, because nobody has opened them yet.
        if (!before.containsAll(list.arrived)) PageNotifications.tell(this, list.arrived)
        val canRetry = list.canLoad(isMetered(params))
        jobFinished(params, canRetry)
        // What is left waits for another kind of network than this job did.
        if (!canRetry && list.canLoad(isMetered = false)) PackJobs.arrange(this, list, soon = true)
    }

    override fun onStopJob(params: JobParameters): Boolean {
        // Answers at once, and what has arrived stays.
        SkyMuxBridge.stopPacking()
        return true
    }

    private fun pack(params: JobParameters) {
        val config = CredentialStore(this).loadConfig() ?: return
        CredentialStore.validateForVpnStart(config)
        val report = SavedPages.pack(this, EngineConfig.relay(this, config).toString(), isMetered(params))
        // Counts only: what someone reads doesn't belong in a log.
        AppLogBuffer.log("PAGES", if (report == null) "Packing did not start" else "Packing ended: $report")
    }

    private fun isMetered(params: JobParameters): Boolean {
        val networks = getSystemService(ConnectivityManager::class.java)
        val capabilities = networks.getNetworkCapabilities(params.network ?: networks.activeNetwork)
        return capabilities?.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) != true
    }
}
