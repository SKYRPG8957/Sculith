// Package loginprofile keeps the probe's offline login tied to the linked packet schema.
package loginprofile

import (
	"context"
	"fmt"

	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
)

func apply(d *minecraft.Dialer, schema int32) error {
	switch schema {
	case 2225:
		d.ClientData.GameVersion = "1.26.63"
	case 2259:
		d.ClientData.GameVersion = "1.26.71"
	default:
		return fmt.Errorf("no Bedrock login version for protocol %d", schema)
	}
	return nil
}

// DialContext leaves an admission probe's deliberately different protocol proposal intact.
func DialContext(ctx context.Context, d minecraft.Dialer, network, address string) (*minecraft.Conn, error) {
	if err := apply(&d, protocol.CurrentProtocol); err != nil {
		return nil, err
	}
	c, err := d.DialContext(ctx, network, address)
	if err != nil {
		return nil, err
	}
	if got, want := c.ClientData().GameVersion, d.ClientData.GameVersion; got != want {
		_ = c.Close()
		return nil, fmt.Errorf("Bedrock %d login used %q, expected %q", protocol.CurrentProtocol, got, want)
	}
	return c, nil
}
