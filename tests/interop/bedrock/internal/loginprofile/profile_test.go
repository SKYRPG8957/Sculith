package loginprofile

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"testing"

	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/login"
)

func TestOfflineLoginVersion(t *testing.T) {
	versions := map[int32]string{2225: "1.26.63", 2259: "1.26.71"}
	if _, ok := versions[protocol.CurrentProtocol]; !ok {
		t.Fatalf("unreviewed login profile %d", protocol.CurrentProtocol)
	}
	key, err := ecdsa.GenerateKey(elliptic.P384(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	for schema, want := range versions {
		t.Run(want, func(t *testing.T) {
			d := minecraft.Dialer{
				IdentityData: login.IdentityData{DisplayName: "ProfileProbe", Identity: "5d2508fb-5313-439e-bc38-41efb2bd03d1"},
				ClientData: login.ClientData{
					GameVersion: protocol.CurrentVersion, DeviceOS: protocol.DeviceAndroid, LanguageCode: "en_GB",
					ServerAddress: "127.0.0.1:19132", SkinID: "ProfileProbe", SkinResourcePatch: "e30=",
				},
				EnableClientCache: true,
			}
			if err := apply(&d, schema); err != nil {
				t.Fatal(err)
			}
			request := login.EncodeOffline(d.IdentityData, d.ClientData, key, d.EnableLegacyAuth)
			identity, client, _, err := login.Parse(request, nil)
			if err != nil {
				t.Fatal(err)
			}
			if client.GameVersion != want || identity.DisplayName != "ProfileProbe" || !d.EnableClientCache {
				t.Fatalf("schema %d: login %q, display %q, cache %t", schema, client.GameVersion, identity.DisplayName, d.EnableClientCache)
			}
		})
	}
}

type changedProposal struct{ minecraft.Protocol }

func (changedProposal) ID() int32 { return protocol.CurrentProtocol - 1 }

func TestProposalDoesNotSelectTheLoginProfile(t *testing.T) {
	d := minecraft.Dialer{Protocol: changedProposal{minecraft.DefaultProtocol}}
	if err := apply(&d, protocol.CurrentProtocol); err != nil {
		t.Fatal(err)
	}
	if d.Protocol.ID() != protocol.CurrentProtocol-1 {
		t.Fatal("admission proposal changed")
	}
	if err := apply(&d, 2260); err == nil {
		t.Fatal("unreviewed protocol silently reused a known login profile")
	}
}
