#import <Foundation/Foundation.h>

// Exchanges methods of react-native-webview with ours of the same name after `aoe_`.
void AoeReplace(Class package, NSArray<NSString *> *names);

// For the methods we add. When the package has one of that name too, only one of the two would run.
void AoeCheckAdded(Class package, NSArray<NSString *> *names);
