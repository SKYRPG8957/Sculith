package sculith.tests;

import java.io.BufferedOutputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.List;
import java.util.Objects;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.chunk.status.ChunkStatus;
import org.bukkit.Bukkit;
import org.bukkit.World;
import org.bukkit.WorldCreator;
import org.bukkit.craftbukkit.CraftWorld;
import org.bukkit.generator.ChunkGenerator;
import org.bukkit.plugin.java.JavaPlugin;

/** Test fixture for an empty, seed-zero Paper server. Never install on a live world. */
public final class TerrainReference extends JavaPlugin {
    private static final int[][] POINTS = {{8, 8}, {-13, -7}, {14, 5}, {-9, 12}};
    private static final int[][] LAND = {{8, 8}, {-13, -7}, {14, 5}, {-9, 12}, {99, 70}};
    // Include both the void and islands. These islands cover the central
    // spikes, a bare slope and chorus plants on the outer islands.
    private static final int[][] ISLANDS = {
        {8, 8}, {-13, -7}, {14, 5}, {-9, 12},
        {2, 0}, {-3, 1}, {0, 3}, {-70, -20}, {80, -73}, {-75, -80}
    };
    private final Path out = getDataFolder().toPath();

    @Override
    public void onEnable() {
        Bukkit.getScheduler().runTask(this, () -> {
            try {
                record();
            } catch (Exception e) {
                getLogger().log(java.util.logging.Level.SEVERE, "Reference capture failed", e);
            }
        });
    }

    private void record() throws IOException {
        if (!"26.4.1".equals(Bukkit.getMinecraftVersion()) || Files.exists(out)) {
            throw new IllegalStateException("Use Paper 26.4.1 and a fresh test directory");
        }
        var worlds = List.copyOf(Bukkit.getWorlds());
        if (worlds.size() != 3 || worlds.stream().anyMatch(w -> w.getSeed() != 0L)) {
            throw new IllegalStateException("Use the three standard dimensions with level-seed=0");
        }
        Files.createDirectories(out);
        for (World world : worlds) {
            String name = switch (world.getEnvironment()) {
                case NORMAL -> "overworld";
                case NETHER -> "nether";
                case THE_END -> "end";
                default -> throw new IllegalStateException("Unexpected dimension");
            };
            int[][] points = switch (world.getEnvironment()) {
                case NORMAL -> LAND;
                case NETHER -> POINTS;
                case THE_END -> ISLANDS;
                default -> throw new IllegalStateException("Unexpected dimension");
            };
            // Record all carved columns before any of the targets are decorated.
            capture(world, name, "carvers", ChunkStatus.TERRAIN, points);
            capture(world, name, "features", ChunkStatus.FEATURES, points);
        }
        // The current combined TERRAIN step no longer exposes a separate
        // surface status. Use the same Nether generator without the carvers.
        var surface = new WorldCreator("sculith_surface_probe")
            .environment(World.Environment.NETHER).seed(0L).generateStructures(true)
            .generator(new ChunkGenerator() {
                @Override public boolean shouldGenerateNoise() { return true; }
                @Override public boolean shouldGenerateSurface() { return true; }
                @Override public boolean shouldGenerateBedrock() { return true; }
                @Override public boolean shouldGenerateStructures() { return true; }
                @Override public boolean shouldGenerateCaves() { return false; }
                @Override public boolean shouldGenerateDecorations() { return false; }
                @Override public boolean shouldGenerateMobs() { return false; }
            }).createWorld();
        capture(Objects.requireNonNull(surface), "nether", "surface", ChunkStatus.TERRAIN, POINTS);
        Files.writeString(out.resolve("version.txt"), Bukkit.getVersion());
        getLogger().info("Terrain reference complete");
    }

    private void capture(World world, String dimension, String stage, ChunkStatus status,
                         int[][] points) throws IOException {
        var source = ((CraftWorld) world).getHandle().getChunkSource();
        for (int[] p : points) {
            int x = p[0], z = p[1];
            var chunk = source.getChunk(x, z, status, true);
            if (chunk == null || chunk.getPersistedStatus() != status) {
                throw new IllegalStateException("Not a fresh column at " + dimension + " " + x + " " + z);
            }
            Path path = out.resolve(dimension + "-" + stage + "-" + x + "-" + z + ".ids");
            try (var stream = new DataOutputStream(new BufferedOutputStream(
                    Files.newOutputStream(path, StandardOpenOption.CREATE_NEW)))) {
                for (int y = world.getMinHeight(); y < world.getMaxHeight(); y++) {
                    for (int dz = 0; dz < 16; dz++) {
                        for (int dx = 0; dx < 16; dx++) {
                            int id = Block.getId(chunk.getBlockState(x * 16 + dx, y, z * 16 + dz));
                            if (id < 0 || id > 65535) throw new IOException("Invalid state ID " + id);
                            stream.writeShort(id);
                        }
                    }
                }
            }
        }
    }
}
