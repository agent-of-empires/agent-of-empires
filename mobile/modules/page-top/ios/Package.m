#import "Package.h"
#import <objc/runtime.h>

void AoeReplace(Class package, NSArray<NSString *> *names) {
  for (NSString *name in names) {
    Method theirs = class_getInstanceMethod(package, NSSelectorFromString(name));
    Method ours = class_getInstanceMethod(package, NSSelectorFromString([@"aoe_" stringByAppendingString:name]));
    if (!theirs) [NSException raise:NSInternalInconsistencyException format:@"react-native-webview has no %@", name];
    method_exchangeImplementations(theirs, ours);
  }
}

void AoeCheckAdded(Class package, NSArray<NSString *> *names) {
  // The list keeps a category's method beside the class's own one of the same name.
  unsigned int count = 0;
  Method *methods = class_copyMethodList(package, &count);
  NSCountedSet<NSString *> *has = [NSCountedSet new];
  for (unsigned int i = 0; i < count; i++) [has addObject:NSStringFromSelector(method_getName(methods[i]))];
  free(methods);
  for (NSString *name in names) {
    if ([has countForObject:name] != 1) {
      [NSException raise:NSInternalInconsistencyException format:@"react-native-webview has its own %@", name];
    }
  }
}
