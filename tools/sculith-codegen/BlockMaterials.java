// Run on the official 26.4 server classpath after java_reports.py (see docs/java-version-compatibility.md).
import com.google.gson.GsonBuilder;
import com.google.gson.JsonArray;
import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;
import net.minecraft.SharedConstants;
import net.minecraft.core.BlockPos;
import net.minecraft.core.registries.BuiltInRegistries;
import net.minecraft.server.Bootstrap;
import net.minecraft.world.level.EmptyBlockGetter;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.shapes.VoxelShape;

class BlockMaterials {
    // These local IDs were appended after the stable Java 26.3 palette.
    private static final int FIRST = 1286;
    private static final int END = 1311;
    private static final int TOOL = 1 << 2;
    private static final int SOLID = 1 << 6;
    private static final EmptyBlockGetter VIEW = EmptyBlockGetter.INSTANCE;
    private static final BlockPos POS = BlockPos.ZERO;

    private static JsonObject read(Path path) throws IOException {
        try (var reader = Files.newBufferedReader(path)) {
            return JsonParser.parseReader(reader).getAsJsonObject();
        }
    }

    private static int wireId(JsonArray runs, int local) {
        for (var entry : runs) {
            var run = entry.getAsJsonArray();
            int start = run.get(0).getAsInt();
            if (local >= start && local <= run.get(1).getAsInt()) return run.get(2).getAsInt() + local - start;
        }
        throw new IllegalArgumentException("Missing local ID " + local);
    }

    private static JsonArray point(double x, double y, double z) {
        var result = new JsonArray();
        result.add(x);
        result.add(y);
        result.add(z);
        return result;
    }

    private static JsonArray indices(JsonArray shapes, VoxelShape shape) {
        var result = new JsonArray();
        for (var box : shape.toAabbs()) {
            var bounds = new JsonObject();
            bounds.add("min", point(box.minX, box.minY, box.minZ));
            bounds.add("max", point(box.maxX, box.maxY, box.maxZ));
            int index = shapes.asList().indexOf(bounds);
            if (index < 0) {
                index = shapes.size();
                shapes.add(bounds);
            }
            result.add(index);
        }
        return result;
    }

    private static void update(JsonObject state, BlockState source, JsonArray shapes, Map<String, Integer> sounds) {
        int flags = state.get("state_flags").getAsInt() & ~(TOOL | SOLID);
        // Other bits include Sculith-specific flags, e.g. waterlogged states count as liquid.
        if (source.requiresCorrectToolForDrops()) flags |= TOOL;
        if (source.isSolid()) flags |= SOLID;
        state.addProperty("state_flags", flags);
        state.addProperty("instrument", source.instrument().getSerializedName());
        state.addProperty("luminance", source.getLightEmission());
        state.addProperty("piston_behavior", source.getPistonPushReaction().name());
        state.addProperty("hardness", source.getDestroySpeed(VIEW, POS));
        // Stable sound indices are also used for 26.3. New sound sets keep their compatible fallback.
        String sound = source.getSounds().orElseThrow().identifier().getPath().toUpperCase(Locale.ROOT);
        if (sounds.containsKey(sound)) state.addProperty("sound_type", sounds.get(sound));
        if (source.hasOffsetFunction()) throw new IllegalArgumentException("Position-dependent shape " + source);
        state.add("collision_shapes", indices(shapes, source.getCollisionShape(VIEW, POS)));
        state.add("outline_shapes", indices(shapes, source.getShape(VIEW, POS)));
    }

    public static void main(String[] args) throws IOException {
        if (args.length != 2) throw new IllegalArgumentException("Usage: BlockMaterials <assets> <output.json>");
        SharedConstants.tryDetectVersion();
        Bootstrap.bootStrap();
        var root = Path.of(args[0]);
        var mappings = read(root.resolve("java/26_4_registries.json"));
        var data = read(root.resolve("blocks.json"));
        var blocks = data.getAsJsonArray("blocks");
        var shapes = data.getAsJsonArray("shapes");
        var sounds = new HashMap<String, Integer>();
        for (var type : data.getAsJsonArray("sound_types")) {
            sounds.put(type.getAsJsonObject().get("name").getAsString(), sounds.size());
        }
        for (int id = FIRST; id < END; id++) {
            var block = blocks.get(id).getAsJsonObject();
            var remote = BuiltInRegistries.BLOCK.byId(wireId(mappings.getAsJsonArray("block"), id));
            var states = block.getAsJsonArray("states");
            var source = remote.getStateDefinition().getPossibleStates();
            String name = BuiltInRegistries.BLOCK.getKey(remote).getPath();
            if (block.get("id").getAsInt() != id || !block.get("name").getAsString().equals(name)
                    || states.size() != source.size()) throw new IllegalArgumentException("Palette mismatch at " + id);
            block.addProperty("slipperiness", remote.getFriction());
            block.addProperty("hardness", remote.defaultDestroyTime());
            block.addProperty("blast_resistance", remote.getExplosionResistance());
            block.addProperty("map_color", remote.defaultBlockState().getMapColor(VIEW, POS).id);
            for (int i = 0; i < states.size(); i++) {
                var state = states.get(i).getAsJsonObject();
                int local = state.get("id").getAsInt();
                boolean isDefault = local == block.get("default_state_id").getAsInt();
                if (wireId(mappings.getAsJsonArray("block_state"), local) != Block.getId(source.get(i))
                        || isDefault != (source.get(i) == remote.defaultBlockState())) {
                    throw new IllegalArgumentException("State mismatch at " + name + " " + local);
                }
                update(state, source.get(i), shapes, sounds);
            }
        }
        try (var writer = Files.newBufferedWriter(Path.of(args[1]))) {
            new GsonBuilder().disableHtmlEscaping().create().toJson(data, writer);
        }
        System.exit(0);
    }
}
