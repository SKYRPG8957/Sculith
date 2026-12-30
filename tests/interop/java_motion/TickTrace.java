package org.sculith.bench;

import com.destroystokyo.paper.event.server.ServerTickEndEvent;
import com.destroystokyo.paper.event.server.ServerTickStartEvent;
import java.io.BufferedWriter;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Instant;
import org.bukkit.event.EventHandler;
import org.bukkit.event.EventPriority;
import org.bukkit.event.Listener;
import org.bukkit.plugin.java.JavaPlugin;

public final class TickTrace extends JavaPlugin implements Listener {
    private final int[] numbers = new int[24000];
    private final int[] online = new int[numbers.length];
    private final long[] started = new long[numbers.length];
    private final long[] ended = new long[numbers.length];
    private final long[] work = new long[numbers.length];
    private int written;
    private int dropped;
    private int active;
    private long began;
    private long offset;

    @Override
    public void onEnable() {
        long low = System.nanoTime();
        Instant epoch = Instant.now();
        offset = epoch.getEpochSecond() * 1_000_000_000L + epoch.getNano()
                 - (low + (System.nanoTime() - low) / 2);
        getServer().getPluginManager().registerEvents(this, this);
        if (getServer().getWorlds().size() != 1) {
            throw new IllegalStateException("expected one loaded world");
        }
        getLogger().info("TickTrace active in one world");
    }

    @EventHandler(priority = EventPriority.LOWEST)
    public void begin(ServerTickStartEvent e) {
        began = System.nanoTime();
        active = e.getTickNumber();
    }

    @EventHandler(priority = EventPriority.MONITOR)
    public void end(ServerTickEndEvent e) {
        long finish = System.nanoTime();
        if (written == numbers.length || active != e.getTickNumber() || began == 0) {
            ++dropped;
            return;
        }

        numbers[written] = e.getTickNumber();
        started[written] = offset + began;
        ended[written] = offset + finish;
        online[written] = getServer().getOnlinePlayers().size();
        work[written] = Math.round(e.getTickDuration() * 1_000_000.0);
        ++written;
        began = 0;
    }

    @Override
    public void onDisable() {
        try (BufferedWriter out = Files.newBufferedWriter(Path.of("paper-tick-trace.tsv"))) {
            out.write("recorded\t" + written + "\tdropped\t" + dropped + "\n");
            for (int i = 0; i < written; i++) {
                out.write(numbers[i] + "\t" + started[i] + "\t" + ended[i] + "\t" + online[i]
                        + "\t" + work[i] + "\n");
            }
        } catch (IOException e) {
            throw new IllegalStateException(e);
        }
    }
}
