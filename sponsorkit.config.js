import fs from "node:fs";
import { defineConfig, resizeImage, tierPresets } from "sponsorkit";

const gccAvatarPath = new URL("./sponsorkit/gcc.png", import.meta.url);

const specialPreset = {
  avatar: {
    size: 110,
  },
  boxWidth: 140,
  boxHeight: 150,
  container: {
    sidePadding: 20,
  },
  name: {
    maxLength: 20,
  },
};

const gccSponsor = {
  sponsor: {
    type: "Organization",
    login: "gcc",
    name: "GCC",
    avatarUrl: "",
    websiteUrl: "https://www.gccofficial.org/",
    linkUrl: "https://www.gccofficial.org/",
  },
  monthlyDollars: 5000,
  privacyLevel: "PUBLIC",
  tierName: "Special Sponsor",
  createdAt: "2026-12-20T00:00:00.000Z",
  provider: "manual",
};

const tanaincSponsor = {
  sponsor: {
    type: "Organization",
    login: "tanainc",
    name: "Tana, Inc.",
    avatarUrl: "https://avatars.githubusercontent.com/u/77619227?v=4",
    websiteUrl: "https://www.tana.inc",
    linkUrl: "https://github.com/tanainc",
  },
  monthlyDollars: 250,
  privacyLevel: "PUBLIC",
  tierName: "Gold Sponsor",
  createdAt: "2026-03-31T00:00:00.000Z",
  provider: "github",
};

export default defineConfig({
  github: { login: "loro-dev", type: "organization" },
  renderer: "tiers",
  formats: ["svg"],
  width: 900,
  onSponsorsAllFetched(sponsors) {
    if (sponsors.some((s) => s.provider === "github" && s.sponsor.login === "tanainc")) {
      return sponsors;
    }

    return [...sponsors, tanaincSponsor];
  },
  async onSponsorsReady(sponsors) {
    // ElevenLabs is pinned in the Diamond tier below.
    sponsors = sponsors.filter((s) => s.sponsor.login?.toLowerCase() !== "elevenlabs");
    if (sponsors.some((s) => s.sponsor.login === "gcc")) {
      return sponsors;
    }

    const avatarBuffer = await resizeImage(fs.readFileSync(gccAvatarPath), 220, "webp");
    return [
      {
        ...gccSponsor,
        sponsor: {
          ...gccSponsor.sponsor,
          avatarBuffer,
        },
      },
      ...sponsors,
    ];
  },
  tiers: [
    { title: "Special", monthlyDollars: 5000, preset: specialPreset },
    {
      title: "Diamond",
      monthlyDollars: 1000,
      preset: tierPresets.xl,
      // SponsorKit sorts by creation date before composing each tier.
      composeBefore(_, sponsors) {
        sponsors.unshift({
          sponsor: {
            type: "Organization",
            login: "elevenlabs",
            name: "ElevenLabs",
            websiteUrl: "https://elevenlabs.io",
            avatarBuffer: fs.readFileSync(new URL("./sponsorkit/elevenlabs.webp", import.meta.url)),
          },
        });
      },
    },
    { title: "Gold", monthlyDollars: 250, preset: tierPresets.xl },
    { title: "Silver", monthlyDollars: 100, preset: tierPresets.large },
    { title: "Bronze", monthlyDollars: 50, preset: tierPresets.base },
    { title: "Backer", preset: tierPresets.base },
  ],
});
