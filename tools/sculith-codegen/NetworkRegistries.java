// Run once per supported official server classpath (see docs/java-version-compatibility.md).
// The synchronized codecs deliberately omit world generation and other server-only data.
import java.io.DataOutputStream;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Set;
import java.util.TreeMap;
import com.google.gson.Gson;
import net.minecraft.tags.TagNetworkSerialization;
import net.minecraft.SharedConstants;
import net.minecraft.core.RegistrySynchronization;
import net.minecraft.nbt.NbtIo;
import net.minecraft.nbt.Tag;
import net.minecraft.nbt.ListTag;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.nbt.NbtOps;
import net.minecraft.resources.RegistryDataLoader;
import net.minecraft.server.Bootstrap;
import net.minecraft.server.RegistryLayer;
import net.minecraft.server.packs.PackType;
import net.minecraft.server.packs.repository.ServerPacksSource;
import net.minecraft.server.packs.resources.MultiPackResourceManager;
import net.minecraft.tags.TagLoader;

class NetworkRegistries {
    // Some codecs use randomized immutable maps. Normalize compound insertion order
    // before writing, preserving the order of every list and every tag member.
    private static Tag canonical(Tag tag) {
        if (tag instanceof CompoundTag compound) {
            var result = new CompoundTag();
            compound.keySet().stream().sorted().forEach(key -> result.put(key, canonical(compound.get(key))));
            return result;
        }
        if (tag instanceof ListTag list) {
            var result = new ListTag();
            for (var item : list) result.add(canonical(item));
            return result;
        }
        return tag;
    }

    public static void main(String[] args) throws IOException {
        SharedConstants.tryDetectVersion();
        Bootstrap.bootStrap();
        Path root = Files.createDirectory(Path.of(args[0]));
        var base = RegistryLayer.createRegistryAccess();
        var vanilla = ServerPacksSource.createVanillaPackSource().fullResources();
        try (var resources = new MultiPackResourceManager(PackType.SERVER_DATA, List.of(vanilla))) {
            TagLoader.loadTagsForExistingRegistries(resources, base.getLayer(RegistryLayer.STATIC))
                .forEach(tags -> tags.apply());
            var staticRegistries = base.getAccessForLoading(RegistryLayer.WORLD);
            var world = RegistryDataLoader.load(resources, staticRegistries.listRegistries().toList(),
                RegistryDataLoader.WORLD_REGISTRIES, Runnable::run).join();
            var all = base.replaceFrom(RegistryLayer.WORLD, world);
            var tags = new TreeMap<String, TreeMap<String, int[]>>();
            TagNetworkSerialization.serializeTagsToNetwork(all).forEach((registry, payload) -> {
                var members = new TreeMap<String, int[]>();
                payload.tags().forEach((name, ids) -> members.put(name.toString(), ids.toIntArray()));
                tags.put(registry.identifier().getPath(), members);
            });
            Files.writeString(root.resolve("tags.json"), new Gson().toJson(tags));
            var order = new TreeMap<String, List<String>>();
            var ops = all.compositeAccess().createSerializationContext(NbtOps.INSTANCE);
            RegistrySynchronization.packRegistries(ops, world, Set.of(), (key, entries) -> {
                try {
                    String id = key.identifier().getPath();
                    order.put(id, entries.stream().map(entry -> entry.id().toString()).toList());
                    Path registry = root.resolve(id);
                    Files.createDirectories(registry);
                    for (var entry : entries) {
                        Path target = registry.resolve(entry.id().getPath() + ".nbt");
                        try (var output = new DataOutputStream(Files.newOutputStream(target))) {
                            NbtIo.writeAnyTag(canonical(entry.data().orElseThrow()), output);
                        }
                    }
                } catch (IOException error) {
                    throw new UncheckedIOException(error);
                }
            });
            Files.writeString(root.resolve("order.json"), new Gson().toJson(order));
        }
    }
}
