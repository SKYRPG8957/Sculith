import java.lang.reflect.Method;
import java.util.Arrays;
import net.fabricmc.api.EnvType;
import net.fabricmc.loader.api.FabricLoader;
import net.fabricmc.loader.impl.launch.knot.Knot;

/** Check the packaged mod against Fabric's transformed game classes without opening a window. */
public final class CompanionLoadTest {
    public static void main(String[] args) throws ReflectiveOperationException {
        ClassLoader client = new Knot(EnvType.CLIENT).init(new String[] {
            "--gameDir", System.getProperty("user.dir")
        });
        String version = FabricLoader.getInstance().getModContainer("minecraft").orElseThrow()
            .getMetadata().getVersion().getFriendlyString();
        if (!version.equals(args[0])) {
            throw new AssertionError("Expected Minecraft " + args[0] + ", loaded " + version);
        }
        Class<?> dialog = client.loadClass("net.minecraft.client.gui.screens.dialog.DialogScreen");
        Class<?> access = client.loadClass("dev.sculith.companion.mixin.DialogAccess");
        if (!access.isAssignableFrom(dialog)
                || dialog.getDeclaredMethod("sculith$getDialog").getReturnType()
                    != client.loadClass("net.minecraft.server.dialog.Dialog")) {
            throw new AssertionError("Missing Companion dialog accessor");
        }

        Class<?> player = client.loadClass("net.minecraft.client.model.player.PlayerModel");
        // Mixin adds its own per-launch prefix to the injection method.
        if (Arrays.stream(player.getDeclaredMethods()).map(Method::getName)
                .noneMatch(name -> name.endsWith("sculith$animate"))) {
            throw new AssertionError("Missing Companion player animation hook");
        }
        Class<?> entry = client.loadClass("dev.sculith.companion.Companion");
        entry.getMethod("onInitializeClient").invoke(entry.getDeclaredConstructor().newInstance());
    }
}
