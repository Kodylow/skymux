package dev.skymux.background

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import dev.skymux.R
import dev.skymux.state.ArrivedPage

/** One notification for every kept page that has loaded and that nobody has opened yet. */
internal object PageNotifications {
    private const val ID_PAGES = 11
    private const val CHANNEL = "skymux_pages"

    fun tell(context: Context, arrived: List<ArrivedPage>) {
        val title = context.resources.getQuantityString(R.plurals.pages_ready, arrived.size, arrived.size)
        val builder = builder(context, title)
            // The lock screen says how many pages, not which.
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setPublicVersion(builder(context, title).build())
            .setContentIntent(open(context, arrived))
            .setAutoCancel(true)
        if (arrived.size == 1) {
            builder.setContentText(arrived[0].title)
        } else {
            val lines = Notification.InboxStyle()
            arrived.asReversed().forEach { lines.addLine(it.title) }
            builder.setContentText(arrived.last().title).setStyle(lines)
        }
        manager(context).notify(ID_PAGES, builder.build())
    }

    fun cancel(context: Context) = manager(context).cancel(ID_PAGES)

    private fun manager(context: Context) = context.getSystemService(NotificationManager::class.java)

    private fun builder(context: Context, title: String): Notification.Builder {
        manager(context).createNotificationChannel(
            NotificationChannel(
                CHANNEL, context.getString(R.string.pages_ready_channel), NotificationManager.IMPORTANCE_DEFAULT,
            ),
        )
        return Notification.Builder(context, CHANNEL).setSmallIcon(R.drawable.ic_stat_skymux).setContentTitle(title)
    }

    private fun open(context: Context, arrived: List<ArrivedPage>): PendingIntent {
        val intent = if (arrived.size == 1) {
            Components.intent(context, Components.SAVED_PAGE).putExtra(Components.EXTRA_URL, arrived[0].url)
        } else {
            Components.intent(context, Components.SAVED_PAGES)
        }
        return PendingIntent.getActivity(
            context, ID_PAGES, intent, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }
}
