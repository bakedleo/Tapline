#include "SongShare.h"

#include <gtest/gtest.h>

using namespace tapline::airplay;

TEST(Song, TitlesMustBeTheSame)
{
    EXPECT_EQ(MatchTitle("Midnight", "Midnight City"), 0);
    EXPECT_EQ(MatchTitle("Go", "Going Under"), 0);
    EXPECT_GT(MatchTitle("Midnight City", "Midnight City (feat. Someone)"), 0);
    EXPECT_GT(MatchTitle("One - 2011 Remaster", "One"), 0);
    EXPECT_GT(MatchTitle("Don\xE2\x80\x99t Stop", "Don't Stop"), 0);
    // the same version first
    EXPECT_GT(MatchTitle("One (Live)", "One (Live)"), MatchTitle("One (Live)", "One"));
}

TEST(Song, ArtistsMayBePartOfEachOther)
{
    EXPECT_EQ(MatchArtist("M83", "M83"), 3);
    EXPECT_EQ(MatchArtist("Haute & Freddy", "Haute and Freddy"), 3);
    EXPECT_EQ(MatchArtist("M83", "M83 & Susanne"), 2);
    EXPECT_EQ(MatchArtist("Air", "Fairground"), 0);
}
